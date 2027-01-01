#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use ochetos_core::cmake_build::CMakeBuild;
use ochetos_core::command_runner::{CancelToken, noop_log};
use ochetos_core::cube_cli::CubeCLI;
use ochetos_core::project::CMakeSettings;
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use uuid::Uuid;

struct TempDir(PathBuf);
impl TempDir {
    fn new(prefix: &str) -> Self {
        let path = std::env::temp_dir().join(format!("ochetos-{prefix}-{}", Uuid::new_v4()));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn setup_default_bundles(registry: &std::path::Path) {
    support::create_bundle_in_registry(registry, "cmake", "3.28.0");
    support::create_bundle_in_registry(registry, "ninja", "1.11.1");
    support::create_bundle_in_registry(registry, "gnu-tools-for-stm32", "12.3.1");
}

#[test]
fn import_checks_cmake_and_reads_visible_presets_without_writing_to_the_project() {
    let temp = TempDir::new("import");
    let dir = &temp.0;
    assert!(CMakeBuild::project_presets(dir).is_err());
    fs::write(dir.join("CMakeLists.txt"), b"project(example NONE)").unwrap();
    assert_eq!(
        CMakeBuild::project_presets(dir).unwrap(),
        Vec::<String>::new()
    );
    let shared = dir.join("CMakePresets.json");
    let user = dir.join("CMakeUserPresets.json");
    let source = r#"{"configurePresets":[{"name":"Release"},{"name":"base","hidden":true}]}"#;
    fs::write(&shared, source).unwrap();
    fs::write(&user, "{").unwrap();
    assert!(CMakeBuild::project_presets(dir).is_err());
    let local = concat!(
        "\u{feff}",
        r#"{"configurePresets":[{"name":"Debug"},{"name":"Release"}]}"#
    );
    fs::write(&user, local).unwrap();
    assert_eq!(
        CMakeBuild::project_presets(dir).unwrap(),
        ["Debug", "Release"]
    );
    assert_eq!(fs::read_to_string(shared).unwrap(), source);
    assert_eq!(fs::read_to_string(user).unwrap(), local);
    assert_eq!(fs::read_dir(dir).unwrap().count(), 3);
}

#[test]
fn invalid_visible_presets_cannot_become_project_defaults() {
    let tmp = TempDir::new("invalid-preset");
    fs::write(tmp.0.join("CMakeLists.txt"), "project(test)").unwrap();
    for name in ["", "   ", "a\tb", "Debug\nRelease"] {
        let data = serde_json::json!({"configurePresets":[{"name":name}]});
        fs::write(tmp.0.join("CMakePresets.json"), data.to_string()).unwrap();
        let err = CMakeBuild::project_presets(&tmp.0).unwrap_err();
        assert_eq!(err.code(), ochetos_core::error::ErrorCode::InvalidConfig);
    }
}

#[test]
fn toolchain_must_resolve_to_a_regular_file_inside_the_imported_project() {
    let tmp = TempDir::new("toolchain-boundary");
    let project = tmp.0.join("project");
    fs::create_dir(&project).unwrap();
    let cache = tmp.0.join("cache");
    let builder = CMakeBuild::new(&cache);
    let cli = support::mock_cube_cli(&tmp.0.join("cube"), HashMap::new());
    let check = |file: &str, key: &str| {
        let settings = CMakeSettings {
            toolchain_file: Some(file.into()),
            ..Default::default()
        };
        let error = builder
            .configure(
                &project,
                &settings,
                &cli,
                false,
                false,
                &CancelToken::new(),
                &noop_log(),
            )
            .unwrap_err();
        assert_eq!(error.code(), ochetos_core::error::ErrorCode::InvalidConfig);
        assert_eq!(error.to_string(), ochetos_core::l10n::tr_args(key, &[file]));
        assert!(!cache.exists());
    };
    check("gone.cmake", "core.cmake.toolchainNotFound");
    fs::create_dir(project.join("dir.cmake")).unwrap();
    check("dir.cmake", "core.project.invalidToolchainPath");
    #[cfg(target_os = "macos")]
    {
        let outside = tmp.0.join("outside.cmake");
        fs::write(&outside, "untouched").unwrap();
        std::os::unix::fs::symlink(&outside, project.join("link.cmake")).unwrap();
        check("link.cmake", "core.project.invalidToolchainPath");
        assert_eq!(fs::read_to_string(outside).unwrap(), "untouched");
    }
}

#[test]
fn configure_parses_presets_file_api_targets_and_builds_artifact() {
    let tmp = TempDir::new("cmake-flow");
    let cube_home = tmp.0.join("cube");
    let registry = cube_home.join("bundles");
    let cache = tmp.0.join("cache");
    let project = tmp.0.join("firmware-proj");
    fs::create_dir_all(&project).unwrap();
    fs::write(project.join("CMakeLists.txt"), b"project(app)\n").unwrap();
    fs::write(project.join("CMakePresets.json"), b"{}").unwrap();
    setup_default_bundles(&registry);

    let cli = support::mock_cube_cli(&cube_home, HashMap::new());
    let builder = CMakeBuild::new(&cache);
    let cancel = CancelToken::new();
    let log = noop_log();

    let presets = builder.presets(&project, &cli, &cancel, &log).unwrap();
    assert_eq!(presets, vec!["Debug".to_string(), "Release".to_string()]);

    let settings = CMakeSettings {
        configure_preset: Some("Debug".into()),
        target: Some("app".into()),
        ..CMakeSettings::default()
    };
    let selection = builder
        .configure(&project, &settings, &cli, false, false, &cancel, &log)
        .unwrap();
    assert_eq!(selection.targets, vec!["app".to_string()]);
    assert_eq!(
        selection.directory.parent().unwrap(),
        dunce::canonicalize(&cache).unwrap()
    );
    assert!(selection.directory.join(".ochetos-project").exists());
    assert!(
        selection
            .directory
            .join(".cmake/api/v1/reply/.ochetos-inputs")
            .exists()
    );

    // Prefer cached build when fingerprint matches
    let cached = builder
        .configure(&project, &settings, &cli, false, true, &cancel, &log)
        .unwrap();
    assert_eq!(cached.directory, selection.directory);

    let artifact = builder.build("app", &selection, &cancel, &log).unwrap();
    assert!(artifact.starts_with(&selection.directory));
    assert!(artifact.is_file());

    #[cfg(target_os = "macos")]
    {
        let api = selection.directory.join(".cmake");
        fs::remove_dir_all(&api).unwrap();
        std::os::unix::fs::symlink(&project, &api).unwrap();
        assert!(
            builder
                .configure(&project, &settings, &cli, false, false, &cancel, &log)
                .is_err()
        );
        assert!(!project.join("api").exists());
        fs::remove_file(api).unwrap();
    }
    let marker = selection.directory.join(".ochetos-project");
    let cmake_cache = selection.directory.join("CMakeCache.txt");
    let foreign = format!("CMAKE_HOME_DIRECTORY:INTERNAL={}\n", cube_home.display());
    fs::write(&cmake_cache, &foreign).unwrap();
    for owner in ["", project.to_str().unwrap()] {
        fs::write(&marker, owner).unwrap();
        assert!(
            builder
                .configure(&project, &settings, &cli, false, false, &cancel, &log)
                .is_err()
        );
        assert_eq!(fs::read_to_string(&cmake_cache).unwrap(), foreign);
        assert_eq!(fs::read_to_string(&marker).unwrap(), owner);
    }
    fs::remove_file(cmake_cache).unwrap();
    fs::write(&marker, "another-project").unwrap();
    assert!(
        builder
            .configure(&project, &settings, &cli, false, false, &cancel, &log)
            .is_err()
    );
    assert_eq!(fs::read_to_string(marker).unwrap(), "another-project");

    // Bundle identity must still isolate caches when the managed Ninja changes.
    support::create_bundle_in_registry(&registry, "ninja", "1.12.1");
    let upgraded = builder
        .configure(&project, &settings, &cli, false, true, &cancel, &log)
        .unwrap();
    assert_ne!(upgraded.directory, selection.directory);
    assert!(artifact.is_file());
}

#[test]
fn cached_selection_honors_current_index_clients_and_target_identity() {
    let tmp = TempDir::new("cached-index");
    let cube = tmp.0.join("cube");
    let project = tmp.0.join("project");
    fs::create_dir(&project).unwrap();
    fs::write(project.join("CMakeLists.txt"), "project(app)").unwrap();
    setup_default_bundles(&cube.join("bundles"));
    let cli = support::mock_cube_cli(&cube, HashMap::new());
    let builder = CMakeBuild::new(tmp.0.join("cache"));
    let cancel = CancelToken::new();
    let settings = CMakeSettings {
        configure_preset: Some("Debug".into()),
        ..Default::default()
    };
    let configure =
        || builder.configure(&project, &settings, &cli, false, true, &cancel, &noop_log());
    let selection = configure().unwrap();
    let dir = &selection.directory;
    let reply = dir.join(".cmake/api/v1/reply");
    let index = reply.join("index-1.json");
    let mut json: serde_json::Value = serde_json::from_slice(&fs::read(&index).unwrap()).unwrap();
    json["reply"]["client-editor"] = serde_json::json!({"query.json":{"responses":[]}});
    fs::write(&index, json.to_string()).unwrap();
    fs::write(reply.join("error-0.json"), "{}").unwrap();
    assert_eq!(configure().unwrap().targets, ["app"]);
    assert_eq!(fs::read_to_string(&index).unwrap(), json.to_string());

    let model = reply.join("codemodel-v2-1.json");
    let original = fs::read(&model).unwrap();
    let mut json: serde_json::Value = serde_json::from_slice(&original).unwrap();
    let target = json["configurations"][0]["targets"][0].clone();
    json["configurations"][0]["targets"][0]["id"] = "stale".into();
    fs::write(&model, json.to_string()).unwrap();
    assert_eq!(
        configure().unwrap_err().to_string(),
        ochetos_core::l10n::tr("core.cmake.missingCodeModel")
    );
    json["configurations"][0]["targets"] = serde_json::json!([target, target]);
    fs::write(&model, json.to_string()).unwrap();
    assert_eq!(
        configure().unwrap_err().to_string(),
        ochetos_core::l10n::tr("core.cmake.duplicateTarget")
    );
    json["configurations"] = serde_json::json!([{}, {}]);
    fs::write(&model, json.to_string()).unwrap();
    assert_eq!(
        configure().unwrap_err().to_string(),
        ochetos_core::l10n::tr("core.cmake.missingCodeModel")
    );

    // The newer failure must trigger a fresh configure instead of using the stale model.
    fs::write(reply.join("error-2.json"), "{}").unwrap();
    assert_eq!(configure().unwrap().targets, ["app"]);
    assert_eq!(fs::read(&model).unwrap(), original);
    let tools = reply.join("toolchains-v1-1.json");
    let unrelated = cube.join("bundles").join("ninja");
    fs::write(
        &tools,
        serde_json::json!({"toolchains":[{"compiler":{"path":unrelated}}]}).to_string(),
    )
    .unwrap();
    assert_eq!(
        configure().unwrap_err().to_string(),
        ochetos_core::l10n::tr("core.cmake.compilerOutsideCube")
    );

    #[cfg(target_os = "macos")]
    {
        let stamp = reply.join(".ochetos-inputs");
        let original = tmp.0.join("other-stamp");
        fs::rename(&stamp, &original).unwrap();
        std::os::unix::fs::symlink(&original, &stamp).unwrap();
        assert_eq!(configure().unwrap().targets, ["app"]);
        assert!(stamp.symlink_metadata().unwrap().is_file());
        assert!(original.is_file());
    }

    fs::remove_file(dir.join(".ochetos-project")).unwrap();
    fs::remove_file(dir.join("CMakeCache.txt")).unwrap();
    assert_eq!(
        configure().unwrap_err().to_string(),
        ochetos_core::l10n::tr("core.cmake.invalidCacheDirectory")
    );
    assert_eq!(builder.clean_all_caches(&cancel).unwrap(), 0);
    assert!(index.is_file());
}

#[test]
fn conflicting_owners_abort_cleanup_before_any_project_is_removed() {
    let tmp = TempDir::new("mixed-owners");
    let project = tmp.0.join("project");
    fs::create_dir(&project).unwrap();
    let cache = tmp.0.join("cache");
    let first = cache.join("1".repeat(64));
    let second = cache.join("2".repeat(64));
    for dir in [&first, &second] {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join(".ochetos-project"), project.to_str().unwrap()).unwrap();
    }
    fs::write(
        second.join("CMakeCache.txt"),
        format!("CMAKE_HOME_DIRECTORY:INTERNAL={}\n", tmp.0.display()),
    )
    .unwrap();
    let builder = CMakeBuild::new(&cache);
    let cancel = CancelToken::new();
    assert!(builder.clean_cache(&project, &cancel).is_err());
    assert!(builder.clean_all_caches(&cancel).is_err());
    for dir in [first, second] {
        assert!(dir.join(".ochetos-project").is_file());
    }
}

#[test]
fn clean_cache_removes_only_target_project_cache_and_preserves_siblings_and_sources() {
    let tmp = TempDir::new("cmake-clean");
    let cube_home = tmp.0.join("cube");
    let registry = cube_home.join("bundles");
    let cache = tmp.0.join("cache");
    let proj_a = tmp.0.join("proj-a");
    let proj_b = tmp.0.join("proj-b");
    for p in [&proj_a, &proj_b] {
        fs::create_dir_all(p).unwrap();
        fs::write(p.join("CMakeLists.txt"), b"project(app)\n").unwrap();
        fs::write(p.join("CMakePresets.json"), b"{}").unwrap();
    }
    setup_default_bundles(&registry);

    let cli = support::mock_cube_cli(&cube_home, HashMap::new());
    let builder = CMakeBuild::new(&cache);
    let cancel = CancelToken::new();
    let log = noop_log();
    let settings = CMakeSettings {
        configure_preset: Some("Debug".into()),
        target: Some("app".into()),
        ..CMakeSettings::default()
    };

    let sel_a = builder
        .configure(&proj_a, &settings, &cli, false, false, &cancel, &log)
        .unwrap();
    let sel_b = builder
        .configure(&proj_b, &settings, &cli, false, false, &cancel, &log)
        .unwrap();
    assert!(sel_a.directory.exists());
    assert!(sel_b.directory.exists());

    builder.clean_cache(&proj_a, &cancel).unwrap();

    assert!(!sel_a.directory.exists());
    assert!(sel_b.directory.exists());
    assert!(proj_a.join("CMakeLists.txt").exists());
    assert!(proj_a.join("CMakePresets.json").exists());
}

#[test]
fn clean_all_caches_removes_only_identified_directories_and_preserves_other_entries() {
    let tmp = TempDir::new("cmake-clean-all");
    let cache = tmp.0.join("cache");
    let project = tmp.0.join("project");
    let first = cache.join("a".repeat(64));
    let second = cache.join("b".repeat(64));
    let unrelated = cache.join("unrelated");
    let uppercase = cache.join("C".repeat(64));
    let unowned_hash = cache.join("e".repeat(64));
    fs::create_dir_all(&first).unwrap();
    fs::create_dir_all(&second).unwrap();
    fs::create_dir_all(&unrelated).unwrap();
    fs::create_dir_all(&uppercase).unwrap();
    fs::create_dir_all(&unowned_hash).unwrap();
    fs::create_dir_all(&project).unwrap();
    fs::write(
        first.join(".ochetos-project"),
        project.join("one").to_str().unwrap(),
    )
    .unwrap();
    fs::write(
        second.join("CMakeCache.txt"),
        format!(
            "CMAKE_HOME_DIRECTORY:INTERNAL={}\n",
            project.join("two").display()
        ),
    )
    .unwrap();
    fs::write(cache.join("notes.txt"), b"keep").unwrap();
    fs::write(unowned_hash.join("keep.txt"), b"keep").unwrap();
    fs::write(project.join("CMakeLists.txt"), b"project(example NONE)").unwrap();
    fs::write(unrelated.join("keep.txt"), b"keep").unwrap();

    #[cfg(unix)]
    let symlink = {
        let path = cache.join("d".repeat(64));
        std::os::unix::fs::symlink(&project, &path).unwrap();
        path
    };

    fs::write(
        unowned_hash.join("CMakeCache.txt"),
        b"CMAKE_HOME_DIRECTORY:INTERNAL=\n",
    )
    .unwrap();
    let builder = CMakeBuild::new(&cache);
    let cancel = CancelToken::new();

    assert_eq!(builder.clean_all_caches(&cancel).unwrap(), 2);
    assert!(!first.exists());
    assert!(!second.exists());
    assert!(unrelated.join("keep.txt").is_file());
    assert!(uppercase.is_dir());
    assert!(unowned_hash.join("keep.txt").is_file());
    assert_eq!(fs::read(cache.join("notes.txt")).unwrap(), b"keep");
    assert!(project.join("CMakeLists.txt").is_file());
    #[cfg(unix)]
    assert!(
        fs::symlink_metadata(&symlink)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(builder.clean_all_caches(&cancel).unwrap(), 0);
}

#[test]
fn clean_all_caches_honors_cancellation_before_removing_cache_directories() {
    let tmp = TempDir::new("cmake-clean-all-cancel");
    let cache = tmp.0.join("cache");
    let first = cache.join("a".repeat(64));
    let second = cache.join("b".repeat(64));
    fs::create_dir_all(&first).unwrap();
    fs::create_dir_all(&second).unwrap();
    let cancel = CancelToken::new();
    cancel.cancel();

    assert!(matches!(
        CMakeBuild::new(&cache).clean_all_caches(&cancel),
        Err(ochetos_core::error::OchetosError::Cancelled)
    ));
    assert!(first.is_dir());
    assert!(second.is_dir());
}

#[test]
#[ignore = "requires OCHETOS_CUBE, installed build bundles and Unix Makefiles support"]
fn cmake_defaults_to_managed_ninja_and_preserves_preset_generators() {
    let tmp = TempDir::new("generators");
    let project = tmp.0.join("project");
    fs::create_dir(&project).unwrap();
    fs::write(
        project.join("CMakeLists.txt"),
        r#"cmake_minimum_required(VERSION 3.21)
set(CMAKE_SYSTEM_NAME Generic)
set(CMAKE_TRY_COMPILE_TARGET_TYPE STATIC_LIBRARY)
project(app C)
add_executable(app main.c)
target_link_options(app PRIVATE -nostdlib -Wl,-e,main)
set_target_properties(app PROPERTIES SUFFIX ".elf")
"#,
    )
    .unwrap();
    fs::write(project.join("main.c"), "int main(void) {return 0;}").unwrap();
    fs::write(project.join("toolchain.cmake"), "").unwrap();
    let presets = r#"{"version":3,"configurePresets":[
        {"name":"default"},
        {"name":"ninja","generator":"Ninja"},
        {"name":"inherited","inherits":"ninja"},
        {"name":"make","generator":"Unix Makefiles"},
        {"name":"inherited-make","inherits":"make"}
    ]}"#;
    fs::write(project.join("CMakePresets.json"), presets).unwrap();
    let cli = CubeCLI::new(std::env::var_os("OCHETOS_CUBE").unwrap().into(), None)
        .unwrap()
        .setting_environment(HashMap::from([(
            "CMAKE_GENERATOR".into(),
            "Unix Makefiles".into(),
        )]));
    let builder = CMakeBuild::new(tmp.0.join("cache"));
    let cancel = CancelToken::new();
    let log = noop_log();
    let ninja = cli
        .tool_status(&cancel)
        .unwrap()
        .build_bundles
        .into_iter()
        .find(|bundle| bundle.name == "ninja")
        .unwrap()
        .path
        .unwrap();
    for (preset, generator) in [
        (None, "Ninja"),
        (Some("default"), "Ninja"),
        (Some("ninja"), "Ninja"),
        (Some("inherited"), "Ninja"),
        (Some("make"), "Unix Makefiles"),
        (Some("inherited-make"), "Unix Makefiles"),
    ] {
        let settings = CMakeSettings {
            configure_preset: preset.map(str::to_owned),
            toolchain_file: preset.is_none().then(|| "toolchain.cmake".to_owned()),
            ..CMakeSettings::default()
        };
        let selection = builder
            .configure(&project, &settings, &cli, false, false, &cancel, &log)
            .unwrap();
        let cache = fs::read_to_string(selection.directory.join("CMakeCache.txt")).unwrap();
        let actual = cache
            .lines()
            .find_map(|line| line.strip_prefix("CMAKE_GENERATOR:INTERNAL="));
        assert_eq!(actual, Some(generator), "{preset:?}");
        if generator == "Ninja" {
            let program = cache
                .lines()
                .find_map(|line| line.strip_prefix("CMAKE_MAKE_PROGRAM:FILEPATH="))
                .unwrap();
            assert!(
                fs::canonicalize(program)
                    .unwrap()
                    .starts_with(fs::canonicalize(&ninja).unwrap())
            );
        }
        assert!(
            builder
                .build("app", &selection, &cancel, &log)
                .unwrap()
                .is_file()
        );
    }
    assert_eq!(
        fs::read_to_string(project.join("CMakePresets.json")).unwrap(),
        presets
    );
}
