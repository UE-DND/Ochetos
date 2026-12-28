//! Core STM32 toolchain management, `CMake` build orchestration, firmware validation,
//! cross-platform subprocess execution, hardware discovery, serial I/O, localization, and updates.

pub mod arm_elf32;
pub mod cli_support;
pub mod cmake_build;
pub mod command_runner;
pub mod cube_bundles;
pub mod cube_cli;
pub mod cube_installation;
pub mod error;
pub mod firmware;
pub mod firmware_image;
pub mod hardware;
pub mod hardware_auto_selection;
pub mod l10n;
pub mod project;
pub mod serial_traffic;
pub mod stm32_workflow;
pub mod updater;

/// Length ready for lossy decoding, excluding only a potentially valid UTF-8 suffix.
fn complete_utf8_len(bytes: &[u8]) -> usize {
    let end = bytes.len();
    // A split character can leave at most three bytes waiting for its completion.
    for start in (end.saturating_sub(3)..end).rev() {
        if bytes[start] & 0xc0 != 0x80 {
            if let Err(err) = str::from_utf8(&bytes[start..])
                && err.error_len().is_none()
            {
                return start;
            }
            break;
        }
    }
    end
}

/// Publishes a fully written, synced file by renaming a sibling temporary
/// file. Cleans up on failure without modifying the previous destination.
pub fn atomic_write_bytes(path: &std::path::Path, bytes: &[u8]) -> error::Result<()> {
    use crate::error::OchetosError;
    use std::fs::File;
    use std::io::Write as _;
    use uuid::Uuid;

    let parent = path
        .parent()
        .ok_or_else(|| OchetosError::tr("core.io.invalidFilePath"))?;
    std::fs::create_dir_all(parent)?;
    let tmp = parent.join(format!(".tmp-{}", Uuid::new_v4()));
    let file = File::create_new(&tmp)?;
    let cleanup = std::mem::DropGuard::new(&tmp, |file| {
        if let Err(err) = std::fs::remove_file(file)
            && err.kind() != std::io::ErrorKind::NotFound
        {
            eprintln!("{}: {err}", file.display());
        }
    });
    // Drop the file before cleanup on write errors, including on Windows.
    let mut file = file;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&tmp, path)?;
    std::mem::DropGuard::dismiss(cleanup);
    Ok(())
}
