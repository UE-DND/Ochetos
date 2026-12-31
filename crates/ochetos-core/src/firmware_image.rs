use crate::arm_elf32;
use crate::error::{ErrorCode, OchetosError, Result};
use crate::firmware::{FirmwareSection, FirmwareUsage};
use std::io::Read;
use std::ops::Range;
use std::path::Path;

const MAX_FIRMWARE_FILE_BYTES: u64 = 64 * 1024 * 1024;
const ADDRESS_LIMIT: u64 = 1u64 << 32;
const HEX_DIGITS: &[u8; 16] = b"0123456789ABCDEF";

/// File-backed firmware bytes and their physical load addresses. Gaps are left unwritten.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FirmwareImage {
    segments: Vec<Segment>,
    binary: bool,
    sections: Option<Vec<FirmwareSection>>,
    executable_ranges: Option<Vec<Range<u64>>>,
}

/// Contiguous byte block at a physical load address.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Segment {
    pub address: u64,
    pub bytes: Vec<u8>,
}

impl Segment {
    /// Half-open physical byte range occupied by this segment.
    #[must_use]
    pub const fn range(&self) -> Range<u64> {
        self.address..(self.address + self.bytes.len() as u64)
    }
}

// Only classify conventional STM32 addresses offline. The programming workflow
// always validates the actual load ranges against the identified chip.
const fn standard_flash(start: u64, end: u64) -> bool {
    start >= FirmwareImage::STANDARD_FLASH_START && end <= 0x0C00_0000
}

fn static_ram_bytes(sections: &[FirmwareSection]) -> Option<usize> {
    let mut ranges = Vec::new();
    for section in sections {
        let start = section.address;
        let end = start + section.bytes as u64;
        if standard_flash(start, end) {
            continue;
        }
        // Use the same SRAM and CCM regions as the vector-table check. An
        // unfamiliar mapping could contain RAM, so avoid a misleading subtotal.
        if !(start >= 0x2000_0000 && end <= 0x4000_0000
            || start >= 0x1000_0000 && end <= 0x1008_0000)
        {
            return None;
        }
        ranges.push((start, end));
    }
    // Linker overlays can share runtime addresses. Count their union once.
    ranges.sort_unstable();
    let mut total = 0;
    let mut covered = 0;
    for (start, end) in ranges {
        total += end.saturating_sub(start.max(covered));
        covered = covered.max(end);
    }
    usize::try_from(total).ok()
}

/// A file snapshot taken before target identification. Raw BIN has no implied address.
#[derive(Debug)]
pub enum FirmwareInput {
    /// An ELF or Intel HEX image with its own load addresses.
    Addressed(FirmwareImage),
    /// Raw bytes awaiting an explicit 32-bit load address.
    Binary(Vec<u8>),
}

impl FirmwareInput {
    /// Whether a standalone file has a supported extension.
    #[must_use]
    pub fn supports(path: &Path) -> bool {
        path.extension().is_some_and(|ext| {
            ["elf", "axf", "out", "hex", "bin"]
                .iter()
                .any(|fmt| ext.eq_ignore_ascii_case(fmt))
        })
    }

    /// Reads once and parses the exact bytes that the user will confirm.
    /// Only `CMake` outputs may override the suffix with ELF magic.
    pub fn read(path: &Path, standalone: bool) -> Result<Self> {
        if standalone && !Self::supports(path) {
            return Err(OchetosError::coded(
                ErrorCode::InvalidConfig,
                "core.image.unsupportedFormat",
            ));
        }
        let data = read_firmware_bytes(path, None, || {
            if standalone {
                OchetosError::coded(ErrorCode::InvalidConfig, "core.image.invalidFile")
            } else {
                OchetosError::coded_args(
                    ErrorCode::Io,
                    "core.image.buildUnavailable",
                    &[&path.display().to_string()],
                )
            }
        })?;
        let format = if !standalone && data.starts_with(b"\x7fELF") {
            "elf"
        } else {
            path.extension().and_then(|s| s.to_str()).unwrap_or("elf")
        };
        if format.eq_ignore_ascii_case("bin") {
            Ok(Self::Binary(data))
        } else {
            FirmwareImage::from_bytes(&data, format, None).map(Self::Addressed)
        }
    }

    /// Checks the target and returns the inclusive range of valid BIN start addresses.
    /// An addressed image needs no user-supplied address.
    pub fn check_target(
        &self,
        capacity: Option<usize>,
    ) -> Result<Option<std::ops::RangeInclusive<u64>>> {
        match self {
            Self::Addressed(image) => {
                image.validate_internal_flash(capacity)?;
                Ok(None)
            }
            Self::Binary(data) => {
                let flash = FirmwareImage::internal_flash(capacity)?;
                let len = data.len() as u64;
                if len == 0 || len > MAX_FIRMWARE_FILE_BYTES {
                    return Err(OchetosError::coded(
                        ErrorCode::InvalidConfig,
                        "core.image.invalidFile",
                    ));
                }
                if len > flash.end - flash.start {
                    return Err(OchetosError::coded_args(
                        ErrorCode::InvalidConfig,
                        "core.image.binaryTooLarge",
                        &[&len.to_string(), &(flash.end - flash.start).to_string()],
                    ));
                }
                Ok(Some(flash.start..=flash.end - len))
            }
        }
    }

    /// Consumes the snapshot without reopening the source or copying the BIN payload.
    pub fn into_image(self, address: Option<u64>) -> Result<FirmwareImage> {
        match self {
            Self::Addressed(image) => Ok(image),
            Self::Binary(data) => FirmwareImage::from_binary(data, address),
        }
    }
}

/// Bounds snapshots from both file selection and programmer uploads before allocation.
pub(crate) fn read_firmware_bytes(
    path: &Path,
    expected_bytes: Option<usize>,
    unavailable: impl Fn() -> OchetosError,
) -> Result<Vec<u8>> {
    let meta = std::fs::metadata(path).map_err(|err| match err.kind() {
        std::io::ErrorKind::NotFound => unavailable(),
        _ => err.into(),
    })?;
    if !meta.is_file() || meta.len() == 0 || expected_bytes.is_some_and(|n| n as u64 != meta.len())
    {
        return Err(unavailable());
    }
    if meta.len() > MAX_FIRMWARE_FILE_BYTES {
        return Err(OchetosError::coded(
            ErrorCode::InvalidConfig,
            "core.image.invalidFile",
        ));
    }
    // A concurrent rebuild can change the file between metadata and EOF.
    let mut data = Vec::with_capacity(meta.len() as usize + 1);
    std::fs::File::open(path)?
        .take(meta.len() + 1)
        .read_to_end(&mut data)?;
    if data.len() as u64 != meta.len() {
        return Err(unavailable());
    }
    Ok(data)
}

impl FirmwareImage {
    /// First byte of the standard STM32 internal Flash mapping.
    pub const STANDARD_FLASH_START: u64 = 0x0800_0000;

    /// Parses a `0x`-prefixed 32-bit hexadecimal load address.
    #[must_use]
    pub fn parse_load_address(input: &str) -> Option<u64> {
        let trimmed = input.trim();
        let hex_digits = trimmed
            .strip_prefix("0x")
            .or_else(|| trimmed.strip_prefix("0X"))?;
        if hex_digits.is_empty()
            || hex_digits.len() > 8
            || !hex_digits.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return None;
        }
        u32::from_str_radix(hex_digits, 16).ok().map(u64::from)
    }

    /// Loads a standalone file, requiring an explicit address for raw BIN.
    pub fn from_file(path: &Path, binary_address: Option<u64>) -> Result<Self> {
        FirmwareInput::read(path, true)?.into_image(binary_address)
    }

    /// Reads a `CMake` executable, recognizing ELF even when it has an arbitrary suffix.
    pub fn from_build(path: &Path, binary_address: Option<u64>) -> Result<Self> {
        FirmwareInput::read(path, false)?.into_image(binary_address)
    }

    fn from_binary(data: Vec<u8>, address: Option<u64>) -> Result<Self> {
        let Some(address) = address.filter(|&a| a < ADDRESS_LIMIT) else {
            return Err(OchetosError::coded(
                ErrorCode::MissingBinaryAddress,
                "core.image.missingBinaryAddress",
            ));
        };
        if data.is_empty()
            || data.len() as u64 > MAX_FIRMWARE_FILE_BYTES
            || address + data.len() as u64 > ADDRESS_LIMIT
        {
            return Err(OchetosError::coded(
                ErrorCode::InvalidConfig,
                "core.image.invalidSegments",
            ));
        }
        Ok(Self {
            segments: vec![Segment {
                address,
                bytes: data,
            }],
            binary: true,
            sections: None,
            executable_ranges: None,
        })
    }

    /// Parses firmware bytes for the given `format` extension.
    pub fn from_bytes(data: &[u8], format: &str, binary_address: Option<u64>) -> Result<Self> {
        if data.is_empty() || data.len() as u64 > MAX_FIRMWARE_FILE_BYTES {
            return Err(OchetosError::coded(
                ErrorCode::InvalidConfig,
                "core.image.invalidFile",
            ));
        }
        let fmt = format.to_ascii_lowercase();
        let (mut raw_segments, sections, executable_ranges) = match fmt.as_str() {
            "elf" | "axf" | "out" => {
                let loads = arm_elf32::load_segments(data)?;
                // Multiple headers may reference the same input bytes. Check the total
                // before copying, even for disjoint physical destinations.
                let total: usize = loads.iter().map(|s| s.file_bytes.len()).sum();
                if total as u64 > MAX_FIRMWARE_FILE_BYTES {
                    return Err(OchetosError::coded(
                        ErrorCode::InvalidConfig,
                        "core.image.loadTooLarge",
                    ));
                }
                let segs: Vec<Segment> = loads
                    .iter()
                    .map(|seg| Segment {
                        address: u64::from(seg.address),
                        bytes: data[seg.file_bytes.clone()].to_vec(),
                    })
                    .collect();
                let execs: Vec<Range<u64>> = loads
                    .iter()
                    .filter(|s| s.executable)
                    .map(|s| {
                        u64::from(s.address)..(u64::from(s.address) + s.file_bytes.len() as u64)
                    })
                    .collect();
                (segs, arm_elf32::sections(data), Some(execs))
            }
            "hex" => (Self::hex_segments(data)?, None, None),
            "bin" => return Self::from_binary(data.to_vec(), binary_address),
            _ => {
                return Err(OchetosError::coded(
                    ErrorCode::InvalidConfig,
                    "core.image.unsupportedFormat",
                ));
            }
        };

        if raw_segments.is_empty() {
            return Err(OchetosError::coded(
                ErrorCode::InvalidConfig,
                "core.image.noWritableData",
            ));
        }

        raw_segments.sort_unstable_by_key(|s| s.address);
        let mut prev_end = 0u64;
        for seg in &raw_segments {
            if seg.bytes.is_empty() || seg.address < prev_end || seg.range().end > ADDRESS_LIMIT {
                return Err(OchetosError::coded(
                    ErrorCode::InvalidConfig,
                    "core.image.invalidSegments",
                ));
            }
            prev_end = seg.range().end;
        }

        Ok(Self {
            segments: raw_segments,
            binary: false,
            sections,
            executable_ranges,
        })
    }

    /// Validated, nonoverlapping load segments in ascending address order.
    #[must_use]
    pub fn segments(&self) -> &[Segment] {
        &self.segments
    }

    /// The single addressed payload when programming a raw BIN file.
    #[must_use]
    pub fn raw_binary(&self) -> Option<&Segment> {
        self.segments.first().filter(|_| self.binary)
    }

    /// Allocated ELF sections, when present and usable for analysis.
    #[must_use]
    pub fn sections(&self) -> Option<&[FirmwareSection]> {
        self.sections.as_deref()
    }

    /// Total bytes to program, excluding holes between segments.
    #[must_use]
    pub fn byte_count(&self) -> usize {
        self.segments.iter().map(|s| s.bytes.len()).sum()
    }

    /// Reports load bytes by physical address and static RAM by runtime address.
    /// A RAM initializer stored in Flash contributes to both measurements.
    #[must_use]
    pub fn usage(&self) -> FirmwareUsage {
        let required_flash_bytes = match (self.segments.first(), self.segments.last()) {
            (Some(first), Some(last)) if standard_flash(first.address, last.range().end) => {
                usize::try_from(last.range().end - Self::STANDARD_FLASH_START).ok()
            }
            _ => None,
        };
        FirmwareUsage {
            load_bytes: self.byte_count(),
            required_flash_bytes,
            ram_bytes: self
                .sections()
                .filter(|s| !s.is_empty())
                .and_then(static_ram_bytes),
        }
    }

    /// Coalesces adjacent segments into half-open physical address ranges.
    #[must_use]
    pub fn ranges(&self) -> Vec<Range<u64>> {
        let mut ranges: Vec<Range<u64>> = Vec::new();
        for seg in &self.segments {
            if let Some(last) = ranges.last_mut()
                && last.end == seg.address
            {
                last.end = seg.range().end;
            } else {
                ranges.push(seg.range());
            }
        }
        ranges
    }

    /// A Flash vector table that refers to an MSP and Thumb reset handler in the image.
    #[must_use]
    pub fn application_start_address(&self) -> Option<u64> {
        let address = if let Some(ref sections) = self.sections {
            let mut vectors = sections.iter().filter(|s| s.name == ".isr_vector");
            let vector = vectors.next()?;
            if vector.bytes < 8 || vectors.next().is_some() {
                return None;
            }
            vector.address
        } else {
            Self::STANDARD_FLASH_START
        };
        if address < Self::STANDARD_FLASH_START || !address.is_multiple_of(128) {
            return None;
        }

        let mut vector = [0u8; 8];
        let mut filled = 0;
        let mut next_address = address;
        for seg in &self.segments {
            if seg.range().contains(&next_address) {
                let offset = (next_address - seg.address) as usize;
                let take = (vector.len() - filled).min(seg.bytes.len() - offset);
                vector[filled..filled + take].copy_from_slice(&seg.bytes[offset..offset + take]);
                filled += take;
                next_address += take as u64;
                if filled == vector.len() {
                    break;
                }
            }
        }
        if filled != vector.len() {
            return None;
        }
        let stack = arm_elf32::word32(&vector, 0);
        let reset = u64::from(arm_elf32::word32(&vector, 4));
        let code = reset & !1;
        let valid_stack = stack.is_multiple_of(4)
            && ((0x1000_0004..=0x1008_0000).contains(&stack)
                || (0x2000_0004..0x4000_0000).contains(&stack));
        let contains_code =
            |range: &Range<u64>| range.contains(&code) && range.contains(&(code + 1));
        let valid_reset = (reset & 1) == 1
            && code >= address + 8
            && self.executable_ranges.as_ref().map_or_else(
                || self.ranges().iter().any(contains_code),
                |ranges| ranges.iter().any(contains_code),
            );
        (valid_stack && valid_reset).then_some(address)
    }

    fn internal_flash(capacity: Option<usize>) -> Result<Range<u64>> {
        let Some(cap) = capacity.filter(|&c| c > 0) else {
            return Err(OchetosError::tr("core.image.unknownFlashCapacity"));
        };
        let cap_u64 = cap as u64;
        if cap_u64 > ADDRESS_LIMIT - Self::STANDARD_FLASH_START {
            return Err(OchetosError::tr("core.image.unknownFlashCapacity"));
        }
        Ok(Self::STANDARD_FLASH_START..Self::STANDARD_FLASH_START + cap_u64)
    }

    /// Rejects images that extend beyond the identified chip's internal Flash.
    pub fn validate_internal_flash(&self, capacity: Option<usize>) -> Result<()> {
        let flash = Self::internal_flash(capacity)?;
        if let Some(invalid) = self
            .segments
            .iter()
            .map(Segment::range)
            .find(|r| r.start < flash.start || r.end > flash.end)
        {
            return Err(OchetosError::tr_args(
                "core.image.addressOutOfFlash",
                &[&Self::address_label(&invalid), &Self::address_label(&flash)],
            ));
        }
        Ok(())
    }

    #[must_use]
    pub fn address_label(range: &Range<u64>) -> String {
        format!("0x{:08X}–0x{:08X}", range.start, range.end - 1)
    }

    /// Exports a contiguous raw binary image spanning lowest to highest load address, filling gaps.
    pub fn flat_binary(&self, fill_byte: u8) -> Result<(u64, Vec<u8>)> {
        let (Some(first), Some(last)) = (self.segments.first(), self.segments.last()) else {
            return Err(OchetosError::tr("core.image.noWritableData"));
        };
        let span = last.range().end - first.address;
        if span == 0 {
            return Err(OchetosError::tr("core.image.invalidSegments"));
        }
        if span > MAX_FIRMWARE_FILE_BYTES {
            return Err(OchetosError::tr("core.image.flatBinarySpanTooLarge"));
        }
        let mut output = vec![fill_byte; span as usize];
        for seg in &self.segments {
            let start = (seg.address - first.address) as usize;
            output[start..start + seg.bytes.len()].copy_from_slice(&seg.bytes);
        }
        Ok((first.address, output))
    }

    /// Serializes all segments as standard Intel HEX with 32-byte data records.
    #[must_use]
    pub fn intel_hex(&self) -> Vec<u8> {
        let mut output = Vec::new();
        let mut upper_address: Option<u64> = None;
        for seg in &self.segments {
            let mut address = seg.address;
            let mut offset = 0usize;
            while offset < seg.bytes.len() {
                let upper = address >> 16;
                if upper_address != Some(upper) {
                    Self::append_record(4, 0, &[(upper >> 8) as u8, upper as u8], &mut output);
                    upper_address = Some(upper);
                }
                let low = (address & 0xFFFF) as usize;
                let count = 32.min(seg.bytes.len() - offset).min(0x10000 - low);
                Self::append_record(
                    0,
                    low as u16,
                    &seg.bytes[offset..offset + count],
                    &mut output,
                );
                address += count as u64;
                offset += count;
            }
        }
        Self::append_record(1, 0, &[], &mut output);
        output
    }

    fn append_record(rec_type: u8, address: u16, bytes: &[u8], output: &mut Vec<u8>) {
        output.push(b':');
        let mut checksum = 0u8;
        let push_byte = |b: u8, out: &mut Vec<u8>| {
            out.push(HEX_DIGITS[(b >> 4) as usize]);
            out.push(HEX_DIGITS[(b & 0x0F) as usize]);
            b
        };
        checksum = checksum.wrapping_add(push_byte(bytes.len() as u8, output));
        checksum = checksum.wrapping_add(push_byte((address >> 8) as u8, output));
        checksum = checksum.wrapping_add(push_byte(address as u8, output));
        checksum = checksum.wrapping_add(push_byte(rec_type, output));
        for &b in bytes {
            checksum = checksum.wrapping_add(push_byte(b, output));
        }
        push_byte(0u8.wrapping_sub(checksum), output);
        output.push(b'\n');
    }

    fn hex_segments(data: &[u8]) -> Result<Vec<Segment>> {
        let Ok(contents) = std::str::from_utf8(data) else {
            return Err(OchetosError::coded(
                ErrorCode::InvalidConfig,
                "core.image.invalidHexEncoding",
            ));
        };
        let mut base = 0u64;
        let mut ended = false;
        let mut segments: Vec<Segment> = Vec::new();
        let mut record = [0u8; 260];
        for (index, line) in contents.lines().enumerate() {
            if line.is_empty() {
                continue;
            }
            let invalid = || {
                OchetosError::coded_args(
                    ErrorCode::InvalidConfig,
                    "core.image.invalidHexRecord",
                    &[(index + 1).to_string().as_str()],
                )
            };
            let text = line.as_bytes();
            if ended
                || text.first() != Some(&b':')
                || !(11..=521).contains(&text.len())
                || text.len().is_multiple_of(2)
            {
                return Err(invalid());
            }
            let bytes = &mut record[..(text.len() - 1) / 2];
            for (byte, pair) in bytes.iter_mut().zip(text[1..].as_chunks::<2>().0) {
                let (Some(hi), Some(lo)) = (hex_digit(pair[0]), hex_digit(pair[1])) else {
                    return Err(invalid());
                };
                *byte = (hi << 4) | lo;
            }
            let count = bytes[0] as usize;
            let address = (usize::from(bytes[1]) << 8) | usize::from(bytes[2]);
            let sum = bytes.iter().copied().fold(0u8, u8::wrapping_add);
            if bytes.len() != count + 5 || sum != 0 {
                return Err(invalid());
            }
            match bytes[3] {
                0 => {
                    if address + count > 0x10000 {
                        return Err(invalid());
                    }
                    if count > 0 {
                        let address = base + address as u64;
                        let payload = &bytes[4..4 + count];
                        if let Some(prev) = segments.last_mut()
                            && prev.range().end == address
                        {
                            prev.bytes.extend_from_slice(payload);
                        } else {
                            segments.push(Segment {
                                address,
                                bytes: payload.to_vec(),
                            });
                        }
                    }
                }
                1 => {
                    if count != 0 || address != 0 {
                        return Err(invalid());
                    }
                    ended = true;
                }
                2 | 4 => {
                    if count != 2 || address != 0 {
                        return Err(invalid());
                    }
                    let ext = (u64::from(bytes[4]) << 8) | u64::from(bytes[5]);
                    base = ext << if bytes[3] == 2 { 4 } else { 16 };
                }
                3 | 5 => {
                    if count != 4 || address != 0 {
                        return Err(invalid());
                    }
                }
                _ => return Err(invalid()),
            }
        }
        if !ended {
            return Err(OchetosError::coded(
                ErrorCode::InvalidConfig,
                "core.image.missingHexEOF",
            ));
        }
        Ok(segments)
    }
}

#[must_use]
pub fn hex_digit(byte: u8) -> Option<u8> {
    (byte as char).to_digit(16).map(|d| d as u8)
}

#[cfg(test)]
pub(crate) mod test_helpers {
    pub fn make_test_elf(stack: u32, reset: u32) -> Vec<u8> {
        // Minimal valid 32-bit ARM ELF (52-byte header + 32-byte PHDR + 16-byte payload)
        let mut elf = vec![0u8; 0x110];
        elf[0..7].copy_from_slice(&[0x7f, b'E', b'L', b'F', 1, 1, 1]);
        elf[16..18].copy_from_slice(&2u16.to_le_bytes()); // ET_EXEC
        elf[18..20].copy_from_slice(&40u16.to_le_bytes()); // EM_ARM
        elf[20..24].copy_from_slice(&1u32.to_le_bytes()); // EV_CURRENT
        elf[28..32].copy_from_slice(&52u32.to_le_bytes()); // e_phoff
        elf[40..42].copy_from_slice(&52u16.to_le_bytes()); // e_ehsize
        elf[42..44].copy_from_slice(&32u16.to_le_bytes()); // e_phentsize
        elf[44..46].copy_from_slice(&1u16.to_le_bytes()); // e_phnum

        let ph = 52;
        elf[ph..ph + 4].copy_from_slice(&1u32.to_le_bytes()); // PT_LOAD
        elf[ph + 4..ph + 8].copy_from_slice(&0x100u32.to_le_bytes()); // p_offset
        elf[ph + 8..ph + 12].copy_from_slice(&0x0800_0000u32.to_le_bytes()); // p_vaddr
        elf[ph + 12..ph + 16].copy_from_slice(&0x0800_0000u32.to_le_bytes()); // p_paddr
        elf[ph + 16..ph + 20].copy_from_slice(&16u32.to_le_bytes()); // p_filesz
        elf[ph + 20..ph + 24].copy_from_slice(&16u32.to_le_bytes()); // p_memsz
        elf[ph + 24..ph + 28].copy_from_slice(&5u32.to_le_bytes()); // PF_R | PF_X

        elf[0x100..0x104].copy_from_slice(&stack.to_le_bytes());
        elf[0x104..0x108].copy_from_slice(&reset.to_le_bytes());
        elf
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_separates_sparse_flash_initializers_from_runtime_allocations() {
        let mut elf = test_helpers::make_test_elf(0x2000_c000, 0x0800_000d);
        // Place four bytes of initialized data in Flash after a gap.
        elf[44..46].copy_from_slice(&2u16.to_le_bytes());
        for (i, word) in [1u32, 0x110, 0x2000_0000, 0x0800_4000, 4, 36, 6, 4]
            .into_iter()
            .enumerate()
        {
            let offset = 84 + i * 4;
            elf[offset..offset + 4].copy_from_slice(&word.to_le_bytes());
        }
        elf.extend_from_slice(b"init");
        let table = elf.len();
        let names = b"\0.text\0.data\0.bss\0.ccmram\0.debug\0";
        let headers = [
            // sh_name, type, flags, runtime address, file offset, size
            [0u32; 6],
            [1, 1, 6, 0x0800_0000, 0x100, 16],
            [7, 1, 3, 0x2000_0000, 0x110, 4],
            [13, 8, 3, 0x2000_0004, 0, 32],
            [18, 8, 3, 0x1000_0000, 0, 64],
            [26, 1, 0, 0, 0, 16],
            [0, 3, 0, 0, table as u32 + 7 * 40, names.len() as u32],
        ];
        elf[32..36].copy_from_slice(&(table as u32).to_le_bytes());
        elf[46..52].copy_from_slice(&[40, 0, 7, 0, 6, 0]);
        for header in headers {
            elf.extend(header.into_iter().flat_map(u32::to_le_bytes));
            elf.extend([0; 16]);
        }
        elf.extend(names);
        let usage = |bytes: &[u8]| {
            FirmwareImage::from_bytes(bytes, "elf", None)
                .unwrap()
                .usage()
        };
        assert_eq!(
            usage(&elf),
            FirmwareUsage {
                load_bytes: 20,
                required_flash_bytes: Some(0x4004),
                ram_bytes: Some(100),
            }
        );

        // The same RAM addresses can be shared by linker overlays.
        let addr = table + 4 * 40 + 12;
        elf[addr..addr + 4].copy_from_slice(&0x2000_0010u32.to_le_bytes());
        assert_eq!(usage(&elf).ram_bytes, Some(80));
        elf[addr..addr + 4].copy_from_slice(&0x6000_0000u32.to_le_bytes());
        assert_eq!(usage(&elf).ram_bytes, None);
    }

    #[test]
    fn parses_elf_validates_vector_table_and_roundtrips_intel_hex() {
        let elf = test_helpers::make_test_elf(0x2000_C000, 0x0800_000D);
        let img = FirmwareImage::from_bytes(&elf, "elf", None).unwrap();
        assert_eq!(img.byte_count(), 16);
        assert_eq!(img.application_start_address(), Some(0x0800_0000));
        assert!(img.validate_internal_flash(Some(64 * 1024)).is_ok());

        let hex_bytes = img.intel_hex();
        let reparsed = FirmwareImage::from_bytes(&hex_bytes, "hex", None).unwrap();
        assert_eq!(reparsed.segments, img.segments);
    }

    #[test]
    fn vector_may_span_segments_but_requires_a_unique_section_and_no_gap() {
        let elf = test_helpers::make_test_elf(0x2000_c000, 0x0800_000d);
        let mut image = FirmwareImage::from_bytes(&elf, "elf", None).unwrap();
        let address = FirmwareImage::STANDARD_FLASH_START;
        let bytes = image.segments[0].bytes.split_off(3);
        image.segments.push(Segment {
            address: address + 3,
            bytes,
        });
        let vector = FirmwareSection {
            index: 1,
            name: ".isr_vector".into(),
            address,
            bytes: 8,
        };
        image.sections = Some(vec![vector.clone()]);
        assert_eq!(image.application_start_address(), Some(address));
        image.segments[1].address += 1;
        assert_eq!(image.application_start_address(), None);
        image.segments[1].address -= 1;
        image.sections = Some(vec![
            vector.clone(),
            FirmwareSection {
                index: 2,
                address: address + 128,
                bytes: 4,
                ..vector
            },
        ]);
        assert_eq!(image.application_start_address(), None);
    }

    #[test]
    fn hex_merges_contiguous_records_across_banks_without_filling_gaps() {
        let mut hex = Vec::new();
        for (kind, offset, bytes) in [
            (4, 0, &[8, 0][..]),
            (0, 0xfffe, &[1, 2]),
            (4, 0, &[8, 1]),
            (0, 0, &[3, 4]),
            (0, 3, &[5]),
            (1, 0, &[]),
        ] {
            FirmwareImage::append_record(kind, offset, bytes, &mut hex);
        }
        let image = FirmwareImage::from_bytes(&hex, "hex", None).unwrap();
        assert_eq!(image.segments.len(), 2);
        assert_eq!(
            image.flat_binary(0xff).unwrap(),
            (0x0800_fffe, vec![1, 2, 3, 4, 0xff, 5])
        );
        assert_eq!(
            FirmwareImage::from_bytes(&image.intel_hex(), "hex", None).unwrap(),
            image
        );
    }

    #[test]
    fn oversized_elf_loads_and_truncated_headers_are_invalid_input() {
        assert_eq!(arm_elf32::sections(&[0; 51]), None);
        let mut elf = test_helpers::make_test_elf(0x2000_c000, 0x0800_000d);
        elf.resize(1024 * 1024 + 4096, 0);
        elf[44..46].copy_from_slice(&65u16.to_le_bytes());
        for i in 0..65 {
            let ph = 52 + i * 32;
            elf[ph..ph + 4].copy_from_slice(&1u32.to_le_bytes());
            elf[ph + 4..ph + 8].copy_from_slice(&4096u32.to_le_bytes());
            elf[ph + 12..ph + 16]
                .copy_from_slice(&(0x0800_0000 + ((i as u32) << 20)).to_le_bytes());
            elf[ph + 16..ph + 20].copy_from_slice(&(1u32 << 20).to_le_bytes());
            elf[ph + 20..ph + 24].copy_from_slice(&(1u32 << 20).to_le_bytes());
        }
        for (input, fmt) in [
            (&elf[..], "elf"),
            (&elf[..51], "elf"),
            (b":0100000001FF", "hex"),
            (b":0100000001FE", "hex"),
        ] {
            assert_eq!(
                FirmwareImage::from_bytes(input, fmt, None)
                    .unwrap_err()
                    .code(),
                ErrorCode::InvalidConfig
            );
        }
    }

    #[test]
    fn build_magic_and_explicit_bin_use_distinct_addresses_on_the_same_snapshot() {
        let path = std::env::temp_dir().join(format!("ochetos-{}.BIN", uuid::Uuid::new_v4()));
        let elf = test_helpers::make_test_elf(0x2000_c000, 0x0800_000d);
        std::fs::write(&path, &elf).unwrap();
        let build = FirmwareInput::read(&path, false).unwrap();
        let bin = FirmwareInput::read(&path, true).unwrap();
        std::fs::remove_file(path).unwrap();

        assert!(build.check_target(Some(15)).is_err());
        assert_eq!(build.check_target(Some(16)).unwrap(), None);
        assert_eq!(
            build.into_image(None).unwrap().segments[0].bytes,
            elf[0x100..]
        );
        assert!(bin.check_target(None).is_err());
        assert!(bin.check_target(Some(usize::MAX)).is_err());
        assert!(bin.check_target(Some(elf.len() - 1)).is_err());
        assert_eq!(
            bin.check_target(Some(elf.len() + 3)).unwrap(),
            Some(0x0800_0000..=0x0800_0003)
        );
        assert_eq!(
            bin.into_image(Some(0x0800_0003)).unwrap().segments[0].bytes,
            elf
        );
    }

    #[test]
    fn bin_load_address_validation_enforces_32bit_hex_bounds() {
        for invalid in ["", "0x", "0x+1", "0x1_00", "0x１２", "0x000000000"] {
            assert_eq!(FirmwareImage::parse_load_address(invalid), None);
        }
        assert_eq!(
            FirmwareImage::parse_load_address("0x08000000"),
            Some(0x0800_0000)
        );
        assert_eq!(
            FirmwareImage::parse_load_address("0X08010000"),
            Some(0x0801_0000)
        );
        assert_eq!(FirmwareImage::parse_load_address("08000000"), None);
        assert_eq!(FirmwareImage::parse_load_address("0x100000000"), None);
        assert_eq!(FirmwareImage::parse_load_address("not_hex"), None);
    }

    #[test]
    fn enforces_binary_address_and_flash_bounds() {
        assert!(FirmwareImage::from_bytes(&[1, 2, 3], "bin", None).is_err());
        let img = FirmwareImage::from_bytes(&[1, 2, 3, 4], "bin", Some(0x0800_0000)).unwrap();
        assert!(img.validate_internal_flash(Some(4)).is_ok());
        assert!(img.validate_internal_flash(Some(2)).is_err());
    }
}
