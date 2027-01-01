use crate::atomic_write_bytes;
use crate::command_runner::{CancelToken, ToolLog};
use crate::cube_bundles::{CubeBuildRuntime, CubeBundle, numeric_compare};
use crate::cube_cli::CubeCLI;
use crate::cube_installation::{is_executable_file, is_strict_subpath, sha256_file};
use crate::error::{ErrorCode, OchetosError, Result, ok_if_found};
use crate::l10n;
use crate::project::{CMakeSettings, ProjectConfiguration};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Validated `CMake` build configuration and discovered executable targets.
#[derive(Clone, Debug)]
pub struct BuildSelection {
    pub targets: Vec<String>,
    pub directory: PathBuf,
    artifacts: HashMap<String, PathBuf>,
    project: PathBuf,
    cli: CubeCLI,
}

/// How a target scan uses the project's cached `CMake` configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfigureMode {
    PreferCached,
    Normal,
    Fresh,
}

/// Read-only `CMake` configure, File API v1 discovery, isolated build, and scoped cache cleanup.
#[derive(Clone, Debug)]
pub struct CMakeBuild {
    cache: PathBuf,
}

impl Default for CMakeBuild {
    fn default() -> Self {
        Self::new(Self::default_cache())
    }
}

impl CMakeBuild {
    const PRESET_FILENAMES: [&'static str; 2] = ["CMakePresets.json", "CMakeUserPresets.json"];
    const OWNERSHIP_FILE: &'static str = ".ochetos-project";

    /// Returns the default per-user build cache root.
    #[must_use]
    pub fn default_cache() -> PathBuf {
        directories::BaseDirs::new().map_or_else(
            || PathBuf::from("Builds"),
            |d| {
                if cfg!(target_os = "macos") {
                    d.cache_dir().join("Ochetos").join("Builds")
                } else {
                    d.data_local_dir()
                        .join("Ochetos")
                        .join("Cache")
                        .join("Builds")
                }
            },
        )
    }

    /// Uses the supplied cache root for configuration and cleanup.
    pub fn new(cache: impl Into<PathBuf>) -> Self {
        Self {
            cache: cache.into(),
        }
    }

    /// Read the local suggestions without running `CMake` or writing into the project.
    /// The managed `CMake` invocation later resolves includes and conditions.
    pub fn project_presets(project: &Path) -> Result<Vec<String>> {
        #[derive(Deserialize)]
        struct Presets {
            #[serde(default, rename = "configurePresets")]
            configure: Vec<Preset>,
        }
        #[derive(Deserialize)]
        struct Preset {
            name: String,
            #[serde(default)]
            hidden: bool,
        }
        match project.join("CMakeLists.txt").metadata() {
            Ok(meta) if meta.is_file() => {}
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => return Err(OchetosError::tr("error.noCMakeLists")),
        }
        let mut names = Vec::new();
        for file in Self::PRESET_FILENAMES {
            let Some(parsed): Option<Presets> = load_optional_json(&project.join(file))? else {
                continue;
            };
            for preset in parsed.configure.into_iter().filter(|p| !p.hidden) {
                CMakeSettings::validate_preset_name(&preset.name)?;
                names.push(preset.name);
            }
        }
        Ok(Self::sorted_presets(&names))
    }

    /// Deduplicates presets and sorts them naturally with Debug first.
    #[must_use]
    pub fn sorted_presets(names: &[String]) -> Vec<String> {
        let mut unique: Vec<String> = names
            .iter()
            .cloned()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        unique.sort_by(|left, right| {
            (left != "Debug")
                .cmp(&(right != "Debug"))
                .then_with(|| {
                    numeric_compare(&left.to_ascii_lowercase(), &right.to_ascii_lowercase())
                })
                .then_with(|| left.cmp(right))
        });
        unique
    }

    /// Preserves the configured preset or optionally chooses the preferred default.
    #[must_use]
    pub fn select_preset(
        names: &[String],
        options: &CMakeSettings,
        choose_default: bool,
    ) -> (Vec<String>, Option<String>) {
        let sorted = Self::sorted_presets(names);
        let default_preset = if choose_default && options.toolchain_file.is_none() {
            sorted.first().cloned()
        } else {
            None
        };
        let selected = options.configure_preset.clone().or(default_preset);
        (sorted, selected)
    }

    /// Keeps a valid target and only selects an unambiguous replacement.
    #[must_use]
    pub fn select_target(
        selected: Option<&str>,
        targets: &[String],
        replace_missing: bool,
    ) -> Option<String> {
        if let Some(sel) = selected
            && targets.iter().any(|t| t == sel)
        {
            return Some(sel.to_string());
        }
        if targets.len() == 1 && (selected.is_none() || replace_missing) {
            return targets.first().cloned();
        }
        None
    }

    /// Discovers executable targets when a preset or toolchain is available.
    #[expect(clippy::too_many_arguments)]
    pub fn discover_targets(
        &self,
        project: &Path,
        configuration: &ProjectConfiguration,
        cli: &CubeCLI,
        mode: ConfigureMode,
        choose_default_preset: bool,
        cancel: &CancelToken,
        log: &ToolLog,
        did_list_presets: impl FnOnce(&[String], Option<&str>),
        will_configure: impl FnOnce(),
    ) -> Result<Option<BuildSelection>> {
        let names = self.presets(project, cli, cancel, log)?;
        cancel.check()?;
        let (sorted_presets, selected_preset) =
            Self::select_preset(&names, &configuration.cmake, choose_default_preset);
        did_list_presets(&sorted_presets, selected_preset.as_deref());

        let mut resolved = configuration.clone();
        resolved.cmake.configure_preset = selected_preset;
        resolved.cmake.validate_configure_preset(&sorted_presets)?;
        resolved.validate()?;

        if resolved.cmake.configure_preset.is_none() && resolved.cmake.toolchain_file.is_none() {
            return Ok(None);
        }

        cancel.check()?;
        will_configure();
        let selection = self.configure(
            project,
            &resolved.cmake,
            cli,
            mode == ConfigureMode::Fresh,
            mode == ConfigureMode::PreferCached,
            cancel,
            log,
        )?;
        Ok(Some(selection))
    }

    /// Lists visible configure presets through the managed `CMake` executable.
    pub fn presets(
        &self,
        project: &Path,
        cli: &CubeCLI,
        cancel: &CancelToken,
        log: &ToolLog,
    ) -> Result<Vec<String>> {
        cancel.check()?;
        if !project.join(Self::PRESET_FILENAMES[0]).try_exists()?
            && !project.join(Self::PRESET_FILENAMES[1]).try_exists()?
        {
            return Ok(Vec::new());
        }
        let result = cli.run(
            &["cmake", "--list-presets=configure"],
            Some(project),
            None,
            cancel,
            log,
        )?;
        result.require_success(&l10n::tr("core.cmake.opListPresets"))?;
        let mut out = Vec::new();
        for line in result.output.lines() {
            let trimmed = line.trim();
            if let Some(rest) = trimmed.strip_prefix('"')
                && let Some(end) = rest.find('"')
            {
                let name = &rest[..end];
                CMakeSettings::validate_preset_name(name)?;
                out.push(name.to_owned());
            }
        }
        Ok(out)
    }

    /// Configures a project in its own cache and reads the generated target model.
    #[expect(clippy::too_many_arguments)]
    pub fn configure(
        &self,
        project: &Path,
        options: &CMakeSettings,
        cli: &CubeCLI,
        fresh: bool,
        prefer_cached: bool,
        cancel: &CancelToken,
        log: &ToolLog,
    ) -> Result<BuildSelection> {
        cancel.check()?;
        let project = dunce::canonicalize(project)?;
        let toolchain = if options.configure_preset.is_some() {
            None
        } else {
            let Some(ref rel) = options.toolchain_file else {
                return Err(OchetosError::coded(
                    ErrorCode::InvalidConfig,
                    "core.cmake.missingPresetAndToolchain",
                ));
            };
            // Validate the destination, but preserve CMake's CMAKE_CURRENT_LIST_DIR
            // when the selected toolchain is a project-local symlink.
            let path = project.join(rel);
            let file = ok_if_found(dunce::canonicalize(&path))?.ok_or_else(|| {
                OchetosError::coded_args(
                    ErrorCode::InvalidConfig,
                    "core.cmake.toolchainNotFound",
                    &[rel],
                )
            })?;
            if !is_strict_subpath(&file, &project) || !file.metadata()?.is_file() {
                return Err(OchetosError::coded(
                    ErrorCode::InvalidConfig,
                    "core.project.invalidToolchainPath",
                ));
            }
            Some((path, file))
        };

        let runtime = cli.build_runtime(cancel)?;
        let key = Self::cache_key(
            &project,
            options,
            toolchain.as_ref().map(|(_, resolved)| resolved.as_path()),
            &runtime,
            cancel,
            log,
        )?;
        cancel.check()?;

        std::fs::create_dir_all(&self.cache)?;
        let cache_root = dunce::canonicalize(&self.cache)?;
        // A relative CLI cache path is relative to Ochetos, while CMake runs in
        // the imported project. Pass the same absolute path to both processes.
        let directory = cache_root.join(key);

        let api = directory.join(".cmake").join("api").join("v1");
        let reply = api.join("reply");
        let query = api.join("query");
        let input_stamp = reply.join(".ochetos-inputs");

        // Check each existing ancestor before creating any directories. Checking
        // only the final query path would already have written through a link.
        for path in [
            directory.clone(),
            directory.join(".cmake"),
            directory.join(".cmake/api"),
            api,
            query.clone(),
            reply.clone(),
        ] {
            if let Some(meta) = ok_if_found(path.symlink_metadata())?
                && (!meta.is_dir() || dunce::canonicalize(&path)? != path)
            {
                return Err(OchetosError::tr("core.cmake.invalidCacheDirectory"));
            }
        }
        let owner = Self::cached_project_path(&directory)?;
        if let Some(path) = &owner
            && path != &project
        {
            return Err(OchetosError::tr("core.cmake.invalidCacheDirectory"));
        }
        // Never adopt an unrelated directory just because its name matches the key.
        if owner.is_none()
            && let Some(mut entries) = ok_if_found(std::fs::read_dir(&directory))?
            && entries.next().transpose()?.is_some()
        {
            return Err(OchetosError::tr("core.cmake.invalidCacheDirectory"));
        }
        if prefer_cached
            && !fresh
            && owner.is_some()
            && let Some(meta) = ok_if_found(input_stamp.symlink_metadata())?
            && meta.is_file()
            && meta.len() == 32
            && let Some(cached_stamp) = ok_if_found(std::fs::read(&input_stamp))?
            && let Some(index) = Self::file_api_index(&reply)?
            && Self::input_fingerprint(&index, &reply, &project, None, cancel)?.as_deref()
                == Some(cached_stamp.as_slice())
        {
            cancel.check()?;
            return Self::selection(&index.model, &reply, &project, &directory, &runtime, cancel);
        }

        cancel.check()?;
        std::fs::create_dir_all(&directory)?;
        atomic_write_bytes(
            &directory.join(Self::OWNERSHIP_FILE),
            project.to_string_lossy().as_bytes(),
        )?;
        std::fs::create_dir_all(&query)?;
        for req in ["codemodel-v2", "toolchains-v1", "cmakeFiles-v1"] {
            atomic_write_bytes(&query.join(req), b"")?;
        }
        ok_if_found(std::fs::remove_dir_all(&reply))?;

        let mut args = vec!["cmake".to_owned()];
        if fresh {
            args.push("--fresh".into());
        }
        if let Some(preset) = &options.configure_preset {
            args.extend(["--preset".into(), preset.clone()]);
        }
        args.extend([
            "-S".into(),
            project.to_string_lossy().into_owned(),
            "-B".into(),
            directory.to_string_lossy().into_owned(),
        ]);
        if let Some(ref gcc) = runtime.gcc
            && let Some(gcc_root) = gcc.parent().and_then(Path::parent)
        {
            args.push(format!(
                "-DARM_GNU_ROOT:PATH={}",
                gcc_root.to_string_lossy()
            ));
            args.push(format!("-DARM_GNU_GCC:FILEPATH={}", gcc.to_string_lossy()));
        }
        if let Some((tc, _)) = toolchain {
            args.extend([
                "--toolchain".into(),
                tc.to_string_lossy().into_owned(),
                format!("-DCMAKE_BUILD_TYPE={}", options.build_type.as_str()),
            ]);
        }

        let args: Vec<_> = args.iter().map(String::as_str).collect();
        let configure_started = SystemTime::now();
        runtime
            .cli
            .run(&args, Some(&project), None, cancel, log)?
            .require_success(&l10n::tr("core.cmake.opConfigure"))?;
        cancel.check()?;
        if ok_if_found(dunce::canonicalize(&reply))?.is_some_and(|resolved| resolved != reply)
            || Self::cached_project_path(&directory)?.as_ref() != Some(&project)
        {
            return Err(OchetosError::tr("core.cmake.invalidCacheDirectory"));
        }
        let index = Self::require_file_api_index(&reply)?;
        let selection =
            Self::selection(&index.model, &reply, &project, &directory, &runtime, cancel)?;
        if let Some(stamp) =
            Self::input_fingerprint(&index, &reply, &project, Some(configure_started), cancel)?
        {
            atomic_write_bytes(&input_stamp, &stamp)?;
        }
        cancel.check()?;
        Ok(selection)
    }

    /// Builds one discovered target and returns its verified output path.
    pub fn build(
        &self,
        target: &str,
        selection: &BuildSelection,
        cancel: &CancelToken,
        log: &ToolLog,
    ) -> Result<PathBuf> {
        cancel.check()?;
        let Some(artifact) = (!target.starts_with('-'))
            .then(|| selection.artifacts.get(target))
            .flatten()
        else {
            return Err(OchetosError::tr("core.cmake.selectTarget"));
        };
        let jobs = std::thread::available_parallelism()
            .map_or(4, |n| n.get().min(8))
            .to_string();
        let dir_str = selection.directory.to_string_lossy().into_owned();
        let result = selection.cli.run(
            &[
                "cmake",
                "--build",
                &dir_str,
                "--target",
                target,
                "--parallel",
                &jobs,
            ],
            Some(&selection.project),
            None,
            cancel,
            log,
        )?;
        result.require_success(&l10n::tr_args("core.cmake.opBuild", &[target]))?;

        cancel.check()?;
        if let Some(path) = ok_if_found(dunce::canonicalize(artifact))? {
            if !is_strict_subpath(&path, &selection.directory) {
                return Err(OchetosError::tr_args(
                    "core.cmake.artifactOutsideBuildDir",
                    &[target],
                ));
            }
            if path.metadata()?.is_file() {
                return Ok(artifact.clone());
            }
        }
        Err(OchetosError::tr_args(
            "core.cmake.artifactNotFound",
            &[target],
        ))
    }

    /// Removes identified build directories belonging to `project` from Ochetos's cache.
    pub fn clean_cache(&self, project: &Path, cancel: &CancelToken) -> Result<()> {
        cancel.check()?;
        let project_canon = dunce::canonicalize(project)?;
        self.remove_cache_entries(cancel, |path| {
            let Some(cached) = Self::cached_project_path(path)? else {
                return Ok(false);
            };
            Ok(cached == project_canon)
        })?;
        Ok(())
    }

    /// Removes every identified Ochetos build directory from the global cache.
    ///
    /// Returns the number of build directories that were removed.
    pub fn clean_all_caches(&self, cancel: &CancelToken) -> Result<usize> {
        self.remove_cache_entries(
            cancel,
            |path| Ok(Self::cached_project_path(path)?.is_some()),
        )
    }

    fn remove_cache_entries(
        &self,
        cancel: &CancelToken,
        mut should_remove: impl FnMut(&Path) -> Result<bool>,
    ) -> Result<usize> {
        cancel.check()?;
        let Some(root) = ok_if_found(dunce::canonicalize(&self.cache))? else {
            return Ok(0);
        };
        let Some(entries) = ok_if_found(std::fs::read_dir(&root))? else {
            return Ok(0);
        };

        // Validate the ownership of the entire selection before deleting the
        // first directory. A conflicting marker must not cause a partial clean.
        let mut selected = Vec::new();
        for entry in entries {
            cancel.check()?;
            let entry = entry?;
            let path = entry.path();
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if name_str.len() != 64
                || !name_str
                    .bytes()
                    .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            {
                continue;
            }
            let meta = std::fs::symlink_metadata(&path)?;
            if !meta.is_dir() || meta.file_type().is_symlink() {
                continue;
            }
            if should_remove(&path)? {
                selected.push(path);
            }
        }
        for path in &selected {
            cancel.check()?;
            std::fs::remove_dir_all(path)?;
        }
        Ok(selected.len())
    }

    fn cached_project_path(directory: &Path) -> Result<Option<PathBuf>> {
        const PREFIX: &str = "CMAKE_HOME_DIRECTORY:INTERNAL=";
        // A stale or empty marker must not mask another project's CMake cache.
        let mut owner: Option<PathBuf> = None;
        for name in [Self::OWNERSHIP_FILE, "CMakeCache.txt"] {
            let file = directory.join(name);
            let Some(meta) = ok_if_found(file.symlink_metadata())? else {
                continue;
            };
            if !meta.is_file() {
                return Err(OchetosError::tr("core.cmake.invalidCacheDirectory"));
            }
            let contents = std::fs::read_to_string(file)?;
            let mut homes = contents
                .lines()
                .filter_map(|line| line.strip_prefix(PREFIX));
            let path = if name == Self::OWNERSHIP_FILE {
                Some(contents.as_str())
            } else {
                let first = homes.next();
                if homes.next().is_some() {
                    return Err(OchetosError::tr("core.cmake.invalidCacheDirectory"));
                }
                first
            };
            let Some(path) = path.filter(|s| !s.trim().is_empty()).map(Path::new) else {
                continue;
            };
            if !path.is_absolute() {
                return Err(OchetosError::tr("core.cmake.invalidCacheDirectory"));
            }
            let resolved =
                ok_if_found(dunce::canonicalize(path))?.unwrap_or_else(|| path.to_owned());
            if resolved == directory
                || is_strict_subpath(&resolved, directory)
                || owner.as_ref().is_some_and(|p| p != &resolved)
            {
                return Err(OchetosError::tr("core.cmake.invalidCacheDirectory"));
            }
            owner = Some(resolved);
        }
        Ok(owner)
    }

    fn file_api_index(reply: &Path) -> Result<Option<IndexedModel>> {
        let Some(entries) = ok_if_found(std::fs::read_dir(reply))? else {
            return Ok(None);
        };
        // CMake 4.1+ leaves the last successful index in place on failure.
        // Compare the suffixes only, giving an error precedence on a tie.
        let mut latest = None;
        for entry in entries {
            let Ok(name) = entry?.file_name().into_string() else {
                continue;
            };
            let Some((kind, suffix)) = name.split_once('-') else {
                continue;
            };
            if matches!(kind, "index" | "error")
                && Path::new(suffix)
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
            {
                latest = latest.max(Some((suffix.to_owned(), kind == "error")));
            }
        }
        let Some((suffix, false)) = latest else {
            return Ok(None);
        };
        let name = format!("index-{suffix}");
        let model: IndexJson = load_json(&Self::json_file(&name, reply)?)?;
        Ok(Some(IndexedModel { name, model }))
    }

    fn require_file_api_index(reply: &Path) -> Result<IndexedModel> {
        Self::file_api_index(reply)?.ok_or_else(|| OchetosError::tr("core.cmake.missingFileAPI"))
    }

    fn input_fingerprint(
        index: &IndexedModel,
        reply: &Path,
        project: &Path,
        unchanged_since: Option<SystemTime>,
        cancel: &CancelToken,
    ) -> Result<Option<Vec<u8>>> {
        let Some(reference) = &index.model.reply.inputs else {
            return Ok(None);
        };
        let model: ConfigureInputsJson = load_json(&Self::json_file(&reference.json_file, reply)?)?;
        if model.version.minor < 1
            || !model.globs_dependent.is_empty()
            || model.inputs.is_empty()
            || Self::uses_included_presets(project)?
        {
            return Ok(None);
        }

        let mut hasher = Sha256::new();
        hasher.update(index.name.as_bytes());
        for input in &model.inputs {
            cancel.check()?;
            let input_path = Path::new(&input.path);
            let candidate = if input_path.is_absolute() {
                input_path.to_path_buf()
            } else {
                project.join(input_path)
            };
            let Some(resolved) = ok_if_found(dunce::canonicalize(&candidate))? else {
                return Ok(None);
            };
            let Some(meta) = ok_if_found(std::fs::metadata(&resolved))? else {
                return Ok(None);
            };
            if !meta.is_file() {
                return Ok(None);
            }
            if let Some(since) = unchanged_since
                && input.is_generated != Some(true)
                && meta.modified()? > since
            {
                return Ok(None);
            }
            let digest = sha256_file(&resolved, cancel)?;
            hasher.update(b"\0");
            hasher.update(resolved.to_string_lossy().as_bytes());
            hasher.update(b"\0");
            hasher.update(digest.as_bytes());
        }
        Ok(Some(hasher.finalize().to_vec()))
    }

    fn uses_included_presets(project: &Path) -> Result<bool> {
        for filename in Self::PRESET_FILENAMES {
            let Some(val): Option<serde_json::Value> = load_optional_json(&project.join(filename))?
            else {
                continue;
            };
            if val
                .get("include")
                .and_then(serde_json::Value::as_array)
                .is_some_and(|inc| !inc.is_empty())
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn selection(
        index: &IndexJson,
        reply: &Path,
        project: &Path,
        directory: &Path,
        runtime: &CubeBuildRuntime,
        cancel: &CancelToken,
    ) -> Result<BuildSelection> {
        let generator = index.cmake.generator.name.as_str();
        if !matches!(generator, "Unix Makefiles" | "Ninja") {
            return Err(OchetosError::tr_args(
                "core.cmake.unsupportedGenerator",
                &[generator],
            ));
        }
        let toolchains_ref = index
            .reply
            .toolchains
            .as_ref()
            .ok_or_else(|| OchetosError::tr("core.cmake.missingToolchains"))?;
        Self::validate_compilers(
            &Self::json_file(&toolchains_ref.json_file, reply)?,
            &runtime.bundles,
        )?;

        let codemodel_ref = index
            .reply
            .codemodel
            .as_ref()
            .ok_or_else(|| OchetosError::tr("core.cmake.missingCodeModel"))?;
        let model: CodeModel = load_json(&Self::json_file(&codemodel_ref.json_file, reply)?)?;
        let mut artifacts = HashMap::new();
        // Both supported generators are single-configuration generators.
        let [config] = model.configurations.as_slice() else {
            return Err(OchetosError::tr("core.cmake.missingCodeModel"));
        };
        for target in &config.targets {
            cancel.check()?;
            let def: TargetDefinition = load_json(&Self::json_file(&target.json_file, reply)?)?;
            if def.name != target.name || def.id != target.id {
                return Err(OchetosError::tr("core.cmake.missingCodeModel"));
            }
            if def.kind != "EXECUTABLE" || !CMakeSettings::is_valid_target_name(&target.name) {
                continue;
            }
            let Some(artifact) = def
                .artifacts
                .first()
                .filter(|a| !a.path.as_os_str().is_empty())
            else {
                return Err(OchetosError::tr_args(
                    "core.cmake.artifactNotFound",
                    &[&target.name],
                ));
            };
            let resolved = directory.join(&artifact.path);
            if !artifact_is_contained(&resolved, directory)? {
                return Err(OchetosError::tr_args(
                    "core.cmake.artifactOutsideBuildDir",
                    &[&target.name],
                ));
            }
            if artifacts.insert(target.name.clone(), resolved).is_some() {
                return Err(OchetosError::tr("core.cmake.duplicateTarget"));
            }
        }
        if artifacts.is_empty() {
            return Err(OchetosError::tr("core.cmake.noExecutableTargets"));
        }

        let mut targets: Vec<String> = artifacts.keys().cloned().collect();
        targets.sort();

        Ok(BuildSelection {
            targets,
            directory: directory.to_path_buf(),
            artifacts,
            project: project.to_path_buf(),
            cli: runtime.cli.clone(),
        })
    }

    fn cache_key(
        project: &Path,
        options: &CMakeSettings,
        toolchain: Option<&Path>,
        runtime: &CubeBuildRuntime,
        cancel: &CancelToken,
        log: &ToolLog,
    ) -> Result<String> {
        let mut identity = vec![
            project.to_string_lossy().into_owned(),
            options.configure_preset.clone().unwrap_or_default(),
            options.toolchain_file.clone().unwrap_or_default(),
            if options.configure_preset.is_none() {
                options.build_type.as_str().to_string()
            } else {
                String::new()
            },
            runtime.cli.executable.to_string_lossy().into_owned(),
            runtime.cli.version(cancel, log)?,
        ];

        let resolved_cmake = runtime.cli.resolve("cmake", cancel, log)?;
        let parsed: serde_json::Value =
            serde_json::from_slice(&resolved_cmake).map_err(|e| OchetosError::Io(e.to_string()))?;
        identity.push(canonical_json(&parsed));

        for b in &runtime.bundles {
            identity.push(format!(
                "{}|{}",
                b.id(),
                b.path
                    .as_ref()
                    .map_or_default(|p| p.to_string_lossy().into_owned())
            ));
        }

        for name in Self::PRESET_FILENAMES {
            let file = project.join(name);
            if file.try_exists()? {
                identity.push(format!("{name}:{}", sha256_file(&file, cancel)?));
            }
        }
        if let Some(tc) = toolchain {
            // Internal links can move between equal files with different relative includes.
            identity.push(format!("resolved:{}", tc.display()));
            identity.push(sha256_file(tc, cancel)?);
        }

        let mut hasher = Sha256::new();
        hasher.update(identity.join("\0").as_bytes());
        Ok(hex::encode(hasher.finalize()))
    }

    fn validate_compilers(file: &Path, bundles: &[CubeBundle]) -> Result<()> {
        #[derive(Deserialize)]
        struct Toolchains {
            toolchains: Vec<Toolchain>,
        }
        #[derive(Deserialize)]
        struct Toolchain {
            compiler: Compiler,
        }
        #[derive(Deserialize)]
        struct Compiler {
            path: Option<PathBuf>,
        }

        let model: Toolchains = load_json(file)?;
        let root = bundles
            .iter()
            .find(|b| b.name == "gnu-tools-for-stm32")
            .and_then(|b| b.path.as_ref())
            .ok_or_else(|| OchetosError::tr("core.cmake.compilerMissing"))?;
        let root = dunce::canonicalize(root)?;
        let mut paths = model
            .toolchains
            .into_iter()
            .filter_map(|t| t.compiler.path)
            .peekable();
        if paths.peek().is_none() {
            return Err(OchetosError::tr("core.cmake.compilerMissing"));
        }
        for path in paths {
            if !path.is_absolute() || !is_strict_subpath(&dunce::canonicalize(&path)?, &root) {
                return Err(OchetosError::tr("core.cmake.compilerOutsideCube"));
            }
            if !is_executable_file(&path) {
                return Err(OchetosError::tr("core.cmake.compilerMissing"));
            }
        }
        Ok(())
    }

    fn json_file(filename: &str, directory: &Path) -> Result<PathBuf> {
        // File API references name files in the reply directory, never paths.
        let candidate = directory.join(filename);
        if Path::new(filename)
            .file_name()
            .is_none_or(|name| name != filename)
            || !candidate.symlink_metadata()?.is_file()
        {
            return Err(OchetosError::tr("core.cmake.fileAPIOutsideDir"));
        }
        Ok(candidate)
    }
}

// An artifact usually does not exist until the first build. Resolve its
// nearest existing ancestor, including symlinks, before accepting the path.
fn artifact_is_contained(path: &Path, directory: &Path) -> Result<bool> {
    for ancestor in path.ancestors() {
        if ok_if_found(ancestor.symlink_metadata())?.is_some() {
            let resolved = dunce::canonicalize(ancestor)?;
            return Ok(is_strict_subpath(&resolved, directory)
                || (ancestor != path && resolved == directory));
        }
        if ancestor.file_name().is_none() {
            return Ok(false);
        }
    }
    Ok(false)
}

fn canonical_json(val: &serde_json::Value) -> String {
    match val {
        serde_json::Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let parts: Vec<String> = keys
                .into_iter()
                .map(|k| {
                    format!(
                        "{}:{}",
                        serde_json::Value::String(k.clone()),
                        canonical_json(&map[k])
                    )
                })
                .collect();
            format!("{{{}}}", parts.join(","))
        }
        serde_json::Value::Array(arr) => {
            let parts: Vec<String> = arr.iter().map(canonical_json).collect();
            format!("[{}]", parts.join(","))
        }
        other => other.to_string(),
    }
}

fn load_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<T> {
    let bytes = std::fs::read(path)?;
    serde_json::from_slice(bytes.trim_prefix(b"\xef\xbb\xbf"))
        .map_err(|e| OchetosError::Io(format!("{}: {e}", path.display())))
}

fn load_optional_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<Option<T>> {
    let Some(bytes) = ok_if_found(std::fs::read(path))? else {
        return Ok(None);
    };
    serde_json::from_slice(bytes.trim_prefix(b"\xef\xbb\xbf"))
        .map(Some)
        .map_err(|e| OchetosError::Io(format!("{}: {e}", path.display())))
}

struct IndexedModel {
    name: String,
    model: IndexJson,
}

#[derive(Deserialize)]
struct ReferenceJson {
    #[serde(rename = "jsonFile")]
    json_file: String,
}

#[derive(Deserialize)]
struct IndexJson {
    cmake: CMakeInfo,
    reply: QueryReplies,
}

#[derive(Deserialize)]
struct CMakeInfo {
    generator: Generator,
}

#[derive(Deserialize)]
struct Generator {
    name: String,
}

// Other clients' replies can contain nested queries or errors, not file references.
#[derive(Deserialize)]
struct QueryReplies {
    #[serde(rename = "cmakeFiles-v1")]
    inputs: Option<ReferenceJson>,
    #[serde(rename = "toolchains-v1")]
    toolchains: Option<ReferenceJson>,
    #[serde(rename = "codemodel-v2")]
    codemodel: Option<ReferenceJson>,
}

#[derive(Deserialize)]
struct ConfigureInputsJson {
    version: InputVersion,
    inputs: Vec<ConfigureInputJson>,
    #[serde(default, rename = "globsDependent")]
    globs_dependent: Vec<serde::de::IgnoredAny>,
}

#[derive(Deserialize)]
struct InputVersion {
    minor: u32,
}

#[derive(Deserialize)]
struct ConfigureInputJson {
    path: String,
    #[serde(rename = "isGenerated")]
    is_generated: Option<bool>,
}

#[derive(Deserialize)]
struct CodeModel {
    configurations: Vec<CodeModelConfiguration>,
}

#[derive(Deserialize)]
struct CodeModelConfiguration {
    #[serde(default)]
    targets: Vec<CodeModelTargetJson>,
}

#[derive(Deserialize)]
struct TargetDefinition {
    id: String,
    name: String,
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    artifacts: Vec<Artifact>,
}

#[derive(Deserialize)]
struct Artifact {
    path: PathBuf,
}

#[derive(Deserialize)]
struct CodeModelTargetJson {
    id: String,
    name: String,
    #[serde(rename = "jsonFile")]
    json_file: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sorts_presets_putting_debug_first_and_selects_targets() {
        let presets = vec![
            "Release".into(),
            "Debug".into(),
            "Config10".into(),
            "Config2".into(),
        ];
        assert_eq!(
            CMakeBuild::sorted_presets(&presets),
            vec!["Debug", "Config2", "Config10", "Release"]
        );

        let targets = vec!["app".into()];
        assert_eq!(
            CMakeBuild::select_target(None, &targets, false),
            Some("app".into())
        );
        assert_eq!(
            CMakeBuild::select_target(Some("old"), &targets, false),
            None
        );
        assert_eq!(
            CMakeBuild::select_target(Some("old"), &targets, true),
            Some("app".into())
        );
    }
}
