use crate::l10n;

/// Memory occupied by a linked image, independent of the connected target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FirmwareUsage {
    /// File-backed load bytes, excluding holes between segments.
    pub load_bytes: usize,
    /// Minimum capacity from the standard Flash base, including offsets and gaps.
    /// Absent when the image uses a different load address space.
    pub required_flash_bytes: Option<usize>,
    /// Allocated runtime bytes in known RAM regions, if the ELF describes them.
    pub ram_bytes: Option<usize>,
}

impl FirmwareUsage {
    /// Localized load size for the build log and firmware inspector.
    #[must_use]
    pub fn load_label(self) -> String {
        let key = if self.required_flash_bytes.is_some() {
            "firmware.flash"
        } else {
            "firmware.load"
        };
        l10n::tr_args(key, &[&l10n::byte_count(self.load_bytes)])
    }

    /// Exact minimum capacity when gaps or a bootloader offset add to the payload size.
    #[must_use]
    pub fn minimum_flash_label(self) -> Option<String> {
        self.required_flash_bytes
            .filter(|&size| size != self.load_bytes)
            .map(|size| l10n::tr_args("firmware.minimumFlash", &[&size.to_string()]))
    }

    /// Localized static RAM size, excluding any dynamic usage at runtime.
    #[must_use]
    pub fn ram_label(self) -> Option<String> {
        self.ram_bytes
            .map(|bytes| l10n::tr_args("firmware.ram", &[&l10n::byte_count(bytes)]))
    }
}

/// An allocated ELF section and its runtime address and size.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FirmwareSection {
    pub index: usize,
    pub name: String,
    pub address: u64,
    pub bytes: usize,
}
