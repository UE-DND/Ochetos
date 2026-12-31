use super::{PendingSafetyAction, Workspace};
use crate::theme::CalloutKind;
use gpui_kit::{App, AppContext as _, Context, Entity, PathPromptOptions};
use std::future::Future;
use std::path::PathBuf;

impl Workspace {
    fn export_file(
        cx: &Context<'_, Self>,
        write: impl FnOnce() -> ochetos_core::error::Result<PathBuf> + Send + 'static,
    ) {
        let task = cx.background_spawn(async move { write() });
        cx.spawn(async move |owner, cx| {
            let res = task.await;
            let _ = owner.update(cx, |this, cx| {
                match res {
                    Ok(path) => this.set_banner(
                        CalloutKind::Success,
                        ochetos_core::l10n::tr_args(
                            "notice.exportedFile",
                            &[&path.display().to_string()],
                        ),
                    ),
                    Err(e) => this.report_error(e, cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn export_log(owner: &Entity<Self>, text: String, cx: &mut App) {
        Self::choose_destination(owner, "Ochetos.log", cx, move |_, path, cx| {
            Self::export_file(cx, move || {
                ochetos_core::atomic_write_bytes(&path, text.as_bytes())?;
                Ok(path)
            });
        });
    }

    pub fn export_artifact(owner: &Entity<Self>, source: PathBuf, binary: bool, cx: &mut App) {
        let destination = source.with_extension(if binary { "bin" } else { "hex" });
        let name = destination
            .file_name()
            .unwrap_or(destination.as_os_str())
            .to_string_lossy();
        Self::choose_destination(owner, &name, cx, move |_, path, cx| {
            Self::export_file(cx, move || {
                export_firmware(&source, &path, binary)?;
                Ok(path)
            });
        });
    }

    pub fn choose_and_flash_firmware(
        ws: &Entity<Self>,
        target: impl Into<super::Target>,
        cx: &App,
    ) {
        let target = target.into();
        Self::choose_path(ws, false, cx, move |w, path, cx| {
            w.request_confirmed_safety_action(
                target,
                PendingSafetyAction::FlashFile {
                    file: path,
                    standalone: true,
                },
                cx,
            );
        });
    }

    // Blocking native panels re-enter App::update when activation or animation
    // events arrive during dispatch. Await the platform receiver outside dispatch.
    fn spawn_path_prompt(
        owner: &Entity<Self>,
        prompt: impl Future<Output = std::result::Result<Option<PathBuf>, String>> + 'static,
        apply: impl FnOnce(&mut Self, PathBuf, &mut Context<'_, Self>) + 'static,
        cx: &App,
    ) {
        let owner = owner.downgrade();
        cx.spawn(async move |cx| {
            let result = prompt.await;
            let _ = owner.update(cx, |ws, cx| match result {
                Ok(Some(path)) => apply(ws, path, cx),
                Ok(None) => {}
                Err(e) => ws.report_error(e, cx),
            });
        })
        .detach();
    }

    pub fn choose_path(
        owner: &Entity<Self>,
        directories: bool,
        cx: &App,
        apply: impl FnOnce(&mut Self, PathBuf, &mut Context<'_, Self>) + 'static,
    ) {
        let selected = cx.prompt_for_paths(PathPromptOptions {
            files: !directories,
            directories,
            multiple: false,
            prompt: None,
        });
        Self::spawn_path_prompt(
            owner,
            async move {
                match selected.await {
                    Ok(Ok(paths)) => Ok(paths.and_then(|mut v| v.pop())),
                    Ok(Err(e)) => Err(e.to_string()),
                    Err(e) => Err(e.to_string()),
                }
            },
            apply,
            cx,
        );
    }

    pub fn choose_destination(
        owner: &Entity<Self>,
        name: &str,
        cx: &mut App,
        apply: impl FnOnce(&mut Self, PathBuf, &mut Context<'_, Self>) + 'static,
    ) {
        let Some(home) = std::env::home_dir() else {
            owner.update(cx, |ws, cx| {
                ws.report_error(ochetos_core::l10n::tr("error.home"), cx);
            });
            return;
        };
        let selected = cx.prompt_for_new_path(&home, Some(name));
        Self::spawn_path_prompt(
            owner,
            async move {
                match selected.await {
                    Ok(r) => r.map_err(|e| e.to_string()),
                    Err(e) => Err(e.to_string()),
                }
            },
            apply,
            cx,
        );
    }

    #[expect(
        clippy::needless_pass_by_value,
        reason = "accepts both owned String and borrowed error values"
    )]
    pub fn report_error(&mut self, error: impl ToString, cx: &mut Context<'_, Self>) {
        self.set_banner(CalloutKind::Danger, error.to_string());
        cx.notify();
    }
}

fn export_firmware(
    source: &std::path::Path,
    destination: &std::path::Path,
    binary: bool,
) -> ochetos_core::error::Result<()> {
    if destination.try_exists()?
        && dunce::canonicalize(source)? == dunce::canonicalize(destination)?
    {
        return Err(ochetos_core::error::OchetosError::tr("error.exportSource"));
    }
    let image = ochetos_core::firmware_image::FirmwareImage::from_build(source, None)?;
    let bytes = if binary {
        image.flat_binary(0xff)?.1
    } else {
        image.intel_hex()
    };
    ochetos_core::atomic_write_bytes(destination, &bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use uuid::Uuid;

    #[test]
    fn export_keeps_the_source_and_previous_destination_on_failure() {
        let root = std::env::temp_dir().join(format!("ochetos-export-{}", Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let source = root.join("output.hex");
        let bin = root.join("output.bin");
        let _cleanup = std::mem::DropGuard::new(root, |dir| fs::remove_dir_all(dir).unwrap());
        let valid = ":0100000001FE\n:00000001FF\n";
        fs::write(&source, valid).unwrap();
        assert!(export_firmware(&source, &source, true).is_err());
        assert_eq!(fs::read_to_string(&source).unwrap(), valid);
        export_firmware(&source, &bin, true).unwrap();
        fs::write(&source, "incomplete").unwrap();
        assert!(export_firmware(&source, &bin, true).is_err());
        assert_eq!(fs::read(&bin).unwrap(), [1]);
    }
}
