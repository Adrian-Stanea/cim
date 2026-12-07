// Copyright (c) 2026 Analog Devices, Inc.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use crate::cli::InstallCommand;
use crate::init_cmd::{filter_git_configs_by_group, parse_group_list};
use crate::python_env::{
    sha256_hex, DependencyPlan, EffectivePythonBackend, NormalizedRequirement,
    PythonEnvironmentPlan, PythonEnvironmentRequest, PythonEnvironmentScope,
    PythonEnvironmentState, ResolvedPythonRuntime,
};
use dsdk_cli::config::SdkConfigCore;
use dsdk_cli::workspace::{
    load_config_with_user_overrides, require_workspace_config, resolve_mirror, WorkspaceMarker,
    OS_DEPS_FILE, PYTHON_DEPS_FILE, WORKSPACE_MARKER_FILE,
};
use dsdk_cli::{config, host, messages, toolchain_manager};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Install system dependencies based on the type specified
pub(crate) fn handle_install_command(install_command: &InstallCommand) {
    let (workspace_path, config_path) = match require_workspace_config() {
        Ok(paths) => paths,
        Err(e) => {
            messages::error(&e);
            std::process::exit(1);
        }
    };

    // Load SDK config with user config overrides applied
    let sdk_config = match load_config_with_user_overrides(&config_path, false) {
        Ok(config) => config,
        Err(e) => {
            messages::error(&format!(
                "Failed to load config file {}: {}",
                config_path.display(),
                e
            ));
            std::process::exit(1);
        }
    };

    match install_command {
        InstallCommand::OsDeps { yes, no_sudo } => {
            handle_install_os_deps(&workspace_path, *yes, *no_sudo)
        }
        InstallCommand::Pip {
            force,
            symlink,
            profile,
            list_profiles,
            include_group,
            exclude_group,
            cert_validation,
            repair,
        } => handle_install_pip(
            &workspace_path,
            &sdk_config,
            PipInstallArgs {
                force: *force,
                symlink: *symlink,
                profile: profile.as_deref(),
                list_profiles: *list_profiles,
                include_group: include_group.as_deref(),
                exclude_group: exclude_group.as_deref(),
                cert_validation: cert_validation.as_deref(),
                repair: *repair,
            },
        ),
        InstallCommand::Toolchains {
            force,
            symlink,
            verbose,
            cert_validation,
        } => handle_install_toolchains(
            &workspace_path,
            &sdk_config,
            *force,
            *symlink,
            *verbose,
            cert_validation.as_deref(),
        ),
        InstallCommand::Tools {
            name,
            list,
            all,
            force,
        } => handle_install_tools(
            &workspace_path,
            &sdk_config,
            name.as_deref(),
            *list,
            *all,
            *force,
        ),
    }
}

/// Process every os-dependencies.yml-family file in the workspace: the
/// primary target's own file, plus one per extends: ancestor.
fn handle_install_os_deps(workspace_path: &Path, yes: bool, no_sudo: bool) {
    if !install_os_deps_from_workspace(workspace_path, yes, no_sudo) {
        messages::error("os-dependencies.yml not found in workspace.");
        messages::error("This file is copied automatically during 'cim init'.");
    }
}

/// CLI options for `cim install pip`, grouped to keep `handle_install_pip`
/// and its helpers from needing a long list of positional parameters.
struct PipInstallArgs<'a> {
    force: bool,
    symlink: bool,
    profile: Option<&'a str>,
    list_profiles: bool,
    include_group: Option<&'a str>,
    exclude_group: Option<&'a str>,
    cert_validation: Option<&'a str>,
    repair: bool,
}

fn handle_install_pip(workspace_path: &Path, sdk_config: &config::SdkConfig, args: PipInstallArgs) {
    let python_deps_files =
        dsdk_cli::workspace::discover_dependency_files(workspace_path, PYTHON_DEPS_FILE);

    if args.list_profiles {
        show_pip_profiles(&python_deps_files);
        return;
    }

    if let Err(e) =
        dsdk_cli::workspace::sync_python_version_file(workspace_path, sdk_config.python_version())
    {
        messages::error(&e.to_string());
        std::process::exit(1);
    }

    if args.repair {
        run_pip_repair(workspace_path, sdk_config, args.cert_validation);
        return;
    }

    let (include_groups, exclude_groups) =
        resolve_pip_group_selection(workspace_path, args.include_group, args.exclude_group);
    let filtered_gits = filter_git_configs_by_group(
        &sdk_config.gits,
        &include_groups,
        &exclude_groups,
        sdk_config.build_folder.as_deref(),
    );

    // Announce non-default flags once up front instead of letting every
    // venv (git-level and workspace-level) repeat the same detail.
    announce_pip_flags(args.force, args.symlink);

    // Per-repo Python deps declared in sdk.yml gits: entries are installed
    // into isolated venvs at .cim/<git>/.venv, independent of the shared
    // workspace venv populated from python-dependencies.yml profiles.
    let git_python_deps_count = install_python_deps_for_gits(
        workspace_path,
        &filtered_gits,
        args.force,
        args.cert_validation,
        sdk_config.python_version(),
        sdk_config.python_backend().unwrap_or_default(),
    );

    // Shared workspace venv from every python-dependencies.yml-family
    // file (docs, lint, and other workspace-wide cim tooling).
    finish_pip_workspace_install(
        workspace_path,
        sdk_config,
        &args,
        &filtered_gits,
        git_python_deps_count,
    );
}

fn run_pip_repair(
    workspace_path: &Path,
    sdk_config: &config::SdkConfig,
    cert_validation: Option<&str>,
) {
    let mirror_path = resolve_mirror(None);
    if let Err(e) = handle_pip_repair(
        workspace_path,
        &mirror_path,
        sdk_config.direnv(),
        sdk_config.python_version(),
        sdk_config.python_backend().unwrap_or_default(),
        cert_validation,
    ) {
        messages::error(&format!(
            "Failed to repair shared virtual environment: {}",
            e
        ));
        std::process::exit(1);
    }
}

fn show_pip_profiles(python_deps_files: &[PathBuf]) {
    if python_deps_files.is_empty() {
        messages::error("python-dependencies.yml not found in workspace.");
        return;
    }
    for path in python_deps_files {
        messages::status(&format!("--- {} ---", path.display()));
        list_available_profiles(path);
    }
}

/// Resolve the include/exclude group selection for `cim install pip`: CLI
/// flags take precedence over the group selection stored in the workspace
/// marker by `cim init`/`cim update`, so per-repo Python deps aren't
/// installed for repos that were excluded and never cloned.
fn resolve_pip_group_selection(
    workspace_path: &Path,
    include_group: Option<&str>,
    exclude_group: Option<&str>,
) -> (Vec<String>, Vec<String>) {
    let (effective_include, effective_exclude): (Option<String>, Option<String>) =
        if include_group.is_some() || exclude_group.is_some() {
            (
                include_group.map(String::from),
                exclude_group.map(String::from),
            )
        } else {
            read_workspace_marker_groups(workspace_path)
        };
    (
        effective_include
            .as_deref()
            .map(parse_group_list)
            .unwrap_or_default(),
        effective_exclude
            .as_deref()
            .map(parse_group_list)
            .unwrap_or_default(),
    )
}

fn read_workspace_marker_groups(workspace_path: &Path) -> (Option<String>, Option<String>) {
    let marker_path = workspace_path.join(WORKSPACE_MARKER_FILE);
    if !marker_path.exists() {
        return (None, None);
    }
    match std::fs::read_to_string(&marker_path) {
        Ok(content) => {
            let marker = noyalib::from_str::<WorkspaceMarker>(&content).ok();
            (
                marker.as_ref().and_then(|m| m.include_groups.clone()),
                marker.as_ref().and_then(|m| m.exclude_groups.clone()),
            )
        }
        Err(_) => (None, None),
    }
}

fn announce_pip_flags(force: bool, symlink: bool) {
    match (force, symlink) {
        (true, true) => messages::status("Reinstalling venvs (--force --symlink)"),
        (true, false) => messages::status("Reinstalling venvs (--force)"),
        (false, true) => messages::status("Using shared mirror venv (--symlink)"),
        (false, false) => {}
    }
}

/// Install each git's own isolated venv from its `python_deps` requirements.
/// Returns how many gits declared `python_deps` at all, for the later
/// success-message wording.
fn install_python_deps_for_gits(
    workspace_path: &Path,
    filtered_gits: &[config::GitConfig],
    force: bool,
    cert_validation: Option<&str>,
    python_version: Option<&str>,
    python_backend: config::PythonBackend,
) -> usize {
    let git_python_deps_count = filtered_gits
        .iter()
        .filter(|g| g.python_deps.is_some())
        .count();
    for git in filtered_gits {
        if let Some(reqs) = &git.python_deps {
            if let Err(e) = install_git_python_deps_with_backend(
                workspace_path,
                &git.name,
                reqs,
                force,
                python_version,
                python_backend,
                cert_validation,
            ) {
                messages::error(&format!(
                    "Failed to install Python deps for '{}': {}",
                    git.name, e
                ));
                std::process::exit(1);
            }
        }
    }
    git_python_deps_count
}

fn finish_pip_workspace_install(
    workspace_path: &Path,
    sdk_config: &config::SdkConfig,
    args: &PipInstallArgs,
    filtered_gits: &[config::GitConfig],
    git_python_deps_count: usize,
) {
    match install_pip_from_workspace(
        workspace_path,
        &PipInstallOptions {
            force: args.force,
            symlink: args.symlink,
            profile_override: args.profile,
            mirror_path: &resolve_mirror(None),
            direnv_cfg: sdk_config.direnv(),
            python_version: sdk_config.python_version(),
            python_backend: sdk_config.python_backend().unwrap_or_default(),
            cert_validation: args.cert_validation,
        },
    ) {
        Ok(true) => {
            if let Err(error) = dsdk_cli::workspace::update_workspace_marker_python_profile_override(
                workspace_path,
                args.profile,
            ) {
                messages::error(&format!(
                    "Python dependencies were installed, but the workspace profile state could not be updated: {}",
                    error
                ));
                std::process::exit(1);
            }
            messages::success(&format!(
                "Python dependencies installed: {} git venv(s), workspace venv OK",
                git_python_deps_count
            ));
        }
        Ok(false) if !filtered_gits.iter().any(|g| g.python_deps.is_some()) => {
            // Nothing to do from either source: report the missing profiles file.
            messages::error("python-dependencies.yml not found in workspace.");
            messages::error("This file is copied automatically during 'cim init'.");
        }
        Ok(false) => {
            messages::success(&format!(
                "Python dependencies installed: {} git venv(s) (no workspace-wide python-dependencies.yml found)",
                git_python_deps_count
            ));
        }
        Err(e) => {
            messages::error(&format!("Failed to install Python packages: {}", e));
            std::process::exit(1);
        }
    }
}

fn handle_install_toolchains(
    workspace_path: &Path,
    sdk_config: &config::SdkConfig,
    force: bool,
    symlink: bool,
    verbose: bool,
    cert_validation: Option<&str>,
) {
    // Set verbose mode for messages module
    dsdk_cli::messages::set_verbose(verbose);

    // Resolve mirror from user config / built-in default.
    // Create toolchain manager and install toolchains
    let toolchain_manager = toolchain_manager::ToolchainManager::new(
        workspace_path.to_path_buf(),
        resolve_mirror(None),
    );

    if let Err(e) = toolchain_manager.install_toolchains(
        sdk_config.toolchains.as_ref(),
        force,
        symlink,
        cert_validation,
    ) {
        messages::error(&format!("Error installing toolchains: {}", e));
        std::process::exit(1);
    }
}

fn handle_install_tools(
    workspace_path: &Path,
    sdk_config: &config::SdkConfig,
    name: Option<&str>,
    list: bool,
    all: bool,
    force: bool,
) {
    // Use sdk_config that already has user overrides applied
    let Some(install_configs) = sdk_config.install.as_ref().filter(|cfgs| !cfgs.is_empty()) else {
        messages::error("No install section found in sdk.yml");
        messages::info("The install section defines components that can be installed.");
        return;
    };

    if list {
        let host_info = host::detect_host_info();
        let applicable: Vec<config::InstallConfig> =
            host::applicable_entries(install_configs, &host_info, "install step", |i| &i.name)
                .into_iter()
                .cloned()
                .collect();
        show_install_targets(&applicable);
        return;
    }

    let Some(target_name) = resolve_install_target_name(name, all) else {
        messages::error("Either provide a component name or use --all or --list");
        return;
    };

    if force && !all {
        remove_install_sentinel(workspace_path, install_configs, name);
    }

    run_install_make_target(workspace_path, &target_name);
}

fn show_install_targets(install_configs: &[config::InstallConfig]) {
    messages::status("Available install targets:");
    for install_cfg in install_configs {
        let sentinel_info = if let Some(sentinel) = install_cfg.sentinel_path() {
            format!(" (sentinel: {})", sentinel)
        } else {
            String::new()
        };
        let deps_info = if let Some(ref deps) = install_cfg.depends_on {
            if !deps.is_empty() {
                format!(" [depends on: {}]", deps.join(", "))
            } else {
                String::new()
            }
        } else {
            String::new()
        };
        messages::status(&format!(
            "  install-{}{}{}",
            install_cfg.name, sentinel_info, deps_info
        ));
    }
    messages::status("");
    messages::status("Use --all to install all components.");
    messages::status("");
    messages::status("Run with: cim install tools <name>");
}

/// Determine which `make install-<target>` target to run, if any.
fn resolve_install_target_name(name: Option<&str>, all: bool) -> Option<String> {
    if all {
        Some("install-all".to_string())
    } else {
        name.map(|n| format!("install-{}", n))
    }
}

/// Remove a component's sentinel file so `--force` triggers a real reinstall.
fn remove_install_sentinel(
    workspace_path: &Path,
    install_configs: &[config::InstallConfig],
    name: Option<&str>,
) {
    let Some(component_name) = name else {
        return;
    };
    let Some(install_cfg) = install_configs
        .iter()
        .find(|cfg| cfg.name == component_name)
    else {
        return;
    };
    let Some(sentinel) = install_cfg.sentinel_path() else {
        return;
    };
    let sentinel_path = workspace_path.join(sentinel);
    if !sentinel_path.exists() {
        return;
    }
    if let Err(e) = std::fs::remove_file(&sentinel_path) {
        messages::info(&format!(
            "Warning: Failed to remove sentinel file {}: {}",
            sentinel_path.display(),
            e
        ));
    } else {
        messages::info(&format!(
            "Removed sentinel file: {}",
            sentinel_path.display()
        ));
    }
}

fn run_install_make_target(workspace_path: &Path, target_name: &str) {
    let makefile_path = workspace_path.join("Makefile");
    if !makefile_path.exists() {
        messages::error("Makefile not found in workspace.");
        messages::info("Run 'cim makefile' first to generate the Makefile.");
        return;
    }

    messages::status(&format!("Running: make {}", target_name));
    let make_status = std::process::Command::new("make")
        .arg(target_name)
        .current_dir(workspace_path)
        .status();

    match make_status {
        Ok(status) => {
            if !status.success() {
                std::process::exit(status.code().unwrap_or(1));
            }
        }
        Err(e) => {
            messages::error(&format!("Failed to run make: {}", e));
            messages::info("Make sure 'make' is installed on your system.");
            std::process::exit(1);
        }
    }
}

/// Get the platform-specific path to a venv's bin/Scripts directory.
///
/// `venv_dir` is the venv directory itself (e.g. `<workspace>/.venv`,
/// `<workspace>/.cim/<git>/.venv`), not a base directory to append `.venv` to.
pub(crate) fn get_venv_bin_dir(venv_dir: &Path) -> PathBuf {
    venv_dir.join({
        #[cfg(windows)]
        {
            "Scripts"
        }

        #[cfg(not(windows))]
        {
            "bin"
        }
    })
}

/// Get the platform-specific Python executable path inside a venv (see
/// [`get_venv_bin_dir`] for what `venv_dir` means).
pub(crate) fn get_venv_python_path(venv_dir: &Path) -> PathBuf {
    get_venv_bin_dir(venv_dir).join({
        #[cfg(windows)]
        {
            "python.exe"
        }

        #[cfg(not(windows))]
        {
            "python3"
        }
    })
}

/// Resolve the workspace's default venv directory, honoring a manifest's
/// `direnv.venv_path` if set (defaults to `.venv`). Only applies to the
/// single workspace-wide venv used for docs/`python-dependencies.yml`
/// profiles -- per-git venvs (`workspace::git_venv_path`) always use a
/// literal `.venv` regardless of this setting.
pub(crate) fn resolve_venv_dir(
    workspace_path: &Path,
    direnv_cfg: Option<&config::DirenvConfig>,
) -> PathBuf {
    let venv_dir_name = direnv_cfg
        .map(|c| c.venv_path_or_default())
        .unwrap_or(".venv");
    workspace_path.join(venv_dir_name)
}

/// Get the platform-specific Python interpreter command.
fn python_command() -> &'static str {
    if cfg!(windows) {
        "python"
    } else {
        "python3"
    }
}

fn symlink_targets(link: &Path, expected_target: &Path) -> io::Result<bool> {
    let actual = std::fs::read_link(link)?;
    let actual = if actual.is_absolute() {
        actual
    } else {
        link.parent().unwrap_or_else(|| Path::new(".")).join(actual)
    };
    Ok(actual == expected_target)
}

fn process_output_details(output: &std::process::Output) -> String {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    match (stdout.trim().is_empty(), stderr.trim().is_empty()) {
        (true, true) => "command produced no output".to_string(),
        (true, false) => stderr.trim().to_string(),
        (false, true) => stdout.trim().to_string(),
        (false, false) => format!("{}\n{}", stdout.trim(), stderr.trim()),
    }
}

fn read_python_version(python: &Path) -> Result<String, Box<dyn std::error::Error>> {
    let output = std::process::Command::new(python)
        .args([
            "-c",
            "import sys; tags={'alpha':'a','beta':'b','candidate':'rc'}; v=f'{sys.version_info.major}.{sys.version_info.minor}.{sys.version_info.micro}'; print(v if sys.version_info.releaselevel == 'final' else v + tags[sys.version_info.releaselevel] + str(sys.version_info.serial))",
        ])
        .output()?;
    if !output.status.success() {
        return Err(format!(
            "Failed to query Python interpreter {}: {}",
            python.display(),
            process_output_details(&output)
        )
        .into());
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn python_version_matches(
    actual: &str,
    requested: &str,
) -> Result<bool, Box<dyn std::error::Error>> {
    let Ok(actual) = config::parse_python_version_pin(actual) else {
        return Ok(false);
    };
    let requested = config::parse_python_version_pin(requested)?;
    Ok(actual.0 == requested.0
        && actual.1 == requested.1
        && requested.2.is_none_or(|patch| actual.2 == Some(patch)))
}

/// Resolve the absolute path of the system Python interpreter that the stdlib
/// venv path would use, so the uv backend can be pinned to the same one.
///
/// Returns `None` if the interpreter cannot be located, in which case uv falls
/// back to its own interpreter discovery.
fn resolve_system_python() -> Option<PathBuf> {
    let output = std::process::Command::new(python_command())
        .args(["-c", "import sys; print(sys.executable)"])
        .output()
        .ok()?;

    if !output.status.success() {
        return None;
    }

    let path = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if path.is_empty() {
        None
    } else {
        Some(PathBuf::from(path))
    }
}

type PythonCandidates = Vec<(PathBuf, Vec<String>)>;

fn python_candidates(request: &str) -> Result<PythonCandidates, Box<dyn std::error::Error>> {
    let (major, minor, patch) = config::parse_python_version_pin(request)?;
    #[cfg(not(windows))]
    let _ = patch;
    let mut candidates = Vec::new();

    #[cfg(windows)]
    {
        let launcher_request = match patch {
            Some(patch) => format!("-V:{}.{}.{}", major, minor, patch),
            None => format!("-V:{}.{}", major, minor),
        };
        candidates.push((PathBuf::from("py"), vec![launcher_request]));
        candidates.push((PathBuf::from("python"), Vec::new()));
    }
    #[cfg(not(windows))]
    {
        candidates.push((
            PathBuf::from(format!("python{}.{}", major, minor)),
            Vec::new(),
        ));
        candidates.push((PathBuf::from(python_command()), Vec::new()));
        candidates.push((PathBuf::from("python"), Vec::new()));
    }

    Ok(candidates)
}

fn resolve_installed_python_with(
    request: &str,
    search_path: Option<&Path>,
    candidates: impl IntoIterator<Item = (PathBuf, Vec<String>)>,
) -> Result<PathBuf, Box<dyn std::error::Error>> {
    for (program, prefix_args) in candidates {
        let mut command = std::process::Command::new(&program);
        command
            .args(&prefix_args)
            .args(["-c", "import sys; print(sys.executable)"]);
        if let Some(search_path) = search_path {
            command.current_dir(search_path);
        }
        let output = command.output();
        let Ok(output) = output else {
            continue;
        };
        if !output.status.success() {
            continue;
        }
        let path_text = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let path = PathBuf::from(path_text);
        let Ok(actual) = read_python_version(&path) else {
            continue;
        };
        if python_version_matches(&actual, request)? {
            return Ok(path);
        }
    }

    Err(format!(
        "Python {} is required by sdk.yml but no matching installed interpreter was found. \
         Install it with uv, pyenv, your OS package manager, or another Python version manager.",
        request
    )
    .into())
}

fn resolve_uv_python(
    uv: &Path,
    request: Option<&str>,
    search_path: Option<&Path>,
    system_python: Option<&Path>,
) -> Result<PathBuf, Box<dyn std::error::Error>> {
    if let Some(system_python) = system_python {
        if request.is_none_or(|request| {
            read_python_version(system_python)
                .ok()
                .is_some_and(|actual| python_version_matches(&actual, request).unwrap_or(false))
        }) {
            return Ok(system_python.to_path_buf());
        }
    }

    if let Some(request) = request {
        for selection in ["--system", "--managed-python"] {
            if let Some(path) = find_uv_python(uv, request, selection, search_path)? {
                return Ok(path);
            }
        }

        let mut install = std::process::Command::new(uv);
        install
            .args(["python", "install", "--no-config", request])
            .current_dir(search_path.unwrap_or(Path::new(".")));
        let output = install.output()?;
        if !output.status.success() {
            return Err(format!(
                "uv could not provision the requested Python {}:\n{}",
                request,
                process_output_details(&output)
            )
            .into());
        }

        if let Some(path) = find_uv_python(uv, request, "--managed-python", search_path)? {
            return Ok(path);
        }
        return Err(format!(
            "uv provisioned Python {} but could not resolve the resulting interpreter",
            request
        )
        .into());
    }

    let path = find_uv_python(uv, "", "--system", search_path)?
        .or_else(|| {
            find_uv_python(uv, "", "--managed-python", search_path)
                .ok()
                .flatten()
        })
        .or_else(resolve_system_python)
        .ok_or("uv could not resolve a Python interpreter")?;
    Ok(path)
}

fn find_uv_python(
    uv: &Path,
    request: &str,
    selection: &str,
    search_path: Option<&Path>,
) -> Result<Option<PathBuf>, Box<dyn std::error::Error>> {
    let mut command = std::process::Command::new(uv);
    command.args(["python", "find", "--no-project", "--no-config", selection]);
    if !request.is_empty() {
        command.arg(request);
    }
    if let Some(search_path) = search_path {
        command.current_dir(search_path);
    }
    let output = command.output()?;
    if !output.status.success() {
        return Ok(None);
    }

    let path = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if path.is_empty() {
        return Ok(None);
    }
    let path = PathBuf::from(path);
    let actual = read_python_version(&path)?;
    if !request.is_empty() && !python_version_matches(&actual, request)? {
        return Err(format!(
            "uv resolved Python {} at {}, but its actual version is {}",
            request,
            path.display(),
            actual
        )
        .into());
    }
    Ok(Some(path))
}

/// Check whether the `uv` binary is available on PATH.
///
/// When present, uv is used as a faster, drop-in backend for creating virtual
/// environments and installing packages. uv produces a standard PEP 405 venv,
/// so the resulting environment is interchangeable with one created by
/// `python3 -m venv`. When absent, cim falls back to the stdlib venv + pip path.
fn uv_available() -> bool {
    std::process::Command::new("uv")
        .arg("--version")
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false)
}

/// A concrete, executable Python toolchain selected from a backend policy.
///
/// The name deliberately differs from `config::PythonBackend`, which is a
/// user-facing policy that can still contain `auto`.
#[derive(Debug, Clone)]
enum ResolvedPythonBackend {
    Uv {
        executable: PathBuf,
        python: PathBuf,
    },
    Pip {
        python: PathBuf,
    },
}

impl ResolvedPythonBackend {
    /// Detect the backend and resolve an installed interpreter when required.
    /// Unpinned work falls back to the historical host `python3` path.
    fn resolve(
        policy: config::PythonBackend,
        request: Option<&str>,
        search_path: Option<&Path>,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let uv = uv_available().then(|| PathBuf::from("uv"));
        let system_python = resolve_system_python();
        Self::resolve_with(
            policy,
            request,
            search_path,
            uv.as_deref(),
            system_python.as_deref(),
        )
    }

    fn resolve_with(
        policy: config::PythonBackend,
        request: Option<&str>,
        search_path: Option<&Path>,
        uv_executable: Option<&Path>,
        system_python: Option<&Path>,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let effective = match policy {
            config::PythonBackend::Auto => {
                if uv_executable.is_some() {
                    config::PythonBackend::Uv
                } else {
                    config::PythonBackend::Pip
                }
            }
            explicit => explicit,
        };

        match effective {
            config::PythonBackend::Pip => {
                let python = match request {
                    Some(request) => {
                        let mut candidates = python_candidates(request)?;
                        if let Some(system_python) = system_python {
                            candidates.insert(0, (system_python.to_path_buf(), Vec::new()));
                        }
                        resolve_installed_python_with(request, search_path, candidates)?
                    }
                    None => system_python
                        .map(Path::to_path_buf)
                        .or_else(resolve_system_python)
                        .unwrap_or_else(|| PathBuf::from(python_command())),
                };
                Ok(Self::Pip { python })
            }
            config::PythonBackend::Uv => {
                let Some(uv) = uv_executable else {
                    return Err(
                        "Python backend 'uv' is required, but the uv executable was not found."
                            .into(),
                    );
                };
                let python = resolve_uv_python(uv, request, search_path, system_python)?;
                Ok(Self::Uv {
                    executable: uv.to_path_buf(),
                    python,
                })
            }
            config::PythonBackend::Auto => unreachable!("auto was resolved above"),
        }
    }

    fn effective_backend(&self) -> EffectivePythonBackend {
        match self {
            Self::Uv { .. } => EffectivePythonBackend::Uv,
            Self::Pip { .. } => EffectivePythonBackend::Pip,
        }
    }

    fn interpreter(&self) -> &Path {
        match self {
            Self::Uv { python, .. } | Self::Pip { python } => python,
        }
    }

    /// Create a venv at `venv_path` (the venv directory itself, not a base
    /// directory -- see [`get_venv_bin_dir`]).
    fn create_venv(&self, venv_path: &Path) -> Result<(), Box<dyn std::error::Error>> {
        match self {
            // `uv venv` creates a standard venv. By default uv does not
            // install pip into it (it expects callers to use `uv pip
            // install`), but the generated Makefiles activate the venv and
            // invoke plain `pip install`, so pip must be physically present.
            // `--seed` installs pip/setuptools/wheel, matching the ensurepip
            // step the stdlib fallback below performs.
            //
            // Resolution has already selected or provisioned the concrete
            // interpreter and verified its version. Passing its path keeps
            // venv creation on that exact selection.
            Self::Uv { executable, python } => {
                let output = std::process::Command::new(executable)
                    .arg("venv")
                    .arg("--seed")
                    .arg("--python")
                    .arg(python)
                    .arg(venv_path)
                    .output()?;

                if !output.status.success() {
                    return Err(format!(
                        "Failed to create virtual environment with uv:\n{}",
                        process_output_details(&output)
                    )
                    .into());
                }
                Ok(())
            }
            Self::Pip { python } => {
                let output = std::process::Command::new(python)
                    .args(["-m", "venv"])
                    .arg(venv_path)
                    .output()?;

                if !output.status.success() {
                    return Err(format!(
                        "Failed to create virtual environment:\n{}",
                        process_output_details(&output)
                    )
                    .into());
                }

                // Bootstrap pip inside the venv.
                let venv_python = get_venv_python_path(venv_path);
                let ensurepip_output = std::process::Command::new(&venv_python)
                    .args(["-m", "ensurepip"])
                    .output()?;

                if !ensurepip_output.status.success() {
                    return Err(format!(
                        "Failed ensure pip in virtual environment:\n{}",
                        process_output_details(&ensurepip_output)
                    )
                    .into());
                }
                let upgrade_pip_output = std::process::Command::new(&venv_python)
                    .args(["-m", "pip", "install", "pip", "--upgrade"])
                    .output()?;

                if !upgrade_pip_output.status.success() {
                    return Err(format!(
                        "Failed to upgrade pip in virtual environment:\n{}",
                        process_output_details(&upgrade_pip_output)
                    )
                    .into());
                }
                Ok(())
            }
        }
    }

    /// Standard PyPI hostnames. The stdlib-pip fallback always trusts these;
    /// `uv` is additionally given the same allowance in "relaxed"/"auto" mode.
    const PYPI_HOSTS: [&'static str; 3] = ["pypi.org", "pypi.python.org", "files.pythonhosted.org"];

    /// Install `install_args` (package specifiers and/or `-r <file>` pairs)
    /// into `venv_python`'s venv. `mode` mirrors
    /// `config::get_cert_validation_mode`'s output: "strict" (default)
    /// changes nothing; "relaxed"/"auto" additionally allow `uv` to skip TLS
    /// verification for the standard PyPI hostnames via
    /// `--allow-insecure-host`, matching the trust boundary the stdlib-pip
    /// fallback already applies unconditionally via `--trusted-host`.
    fn pip_install(
        &self,
        venv_python: &Path,
        install_args: &[String],
        cwd: &Path,
        mode: &str,
    ) -> Result<std::process::ExitStatus, Box<dyn std::error::Error>> {
        // Don't pass `--python <path>` to `uv pip install`: uv resolves it by
        // the interpreter's real (symlink-followed) identity, so two venvs
        // seeded from the same underlying system python (e.g. one in the
        // mirror, one local) can make uv confuse them. Setting `VIRTUAL_ENV`
        // to this venv's root -- the same signal `source .venv/bin/activate`
        // sends -- is the unambiguous way to pin uv (and pip) at this exact
        // venv instead.
        //
        // That alone isn't sufficient, though: uv also caches "is this
        // package already satisfied" keyed by the underlying interpreter's
        // identity rather than by the specific venv directory. Two venvs
        // seeded from the same system python (very common with cim's
        // mirror+local venvs) can make uv report a package as already
        // installed ("Checked N packages", no actual change) when it's only
        // present in the *other* venv, silently leaving this one without it
        // despite a reported success. `--refresh` forces uv to re-verify
        // against the real target instead of trusting that stale cache.
        // Confirmed necessary and sufficient by reproducing the bug end to
        // end: without --refresh a package installed into a --symlink mirror
        // venv was reported as already satisfied (and never actually
        // installed) after `--force` recreated a local venv from the same
        // system python; with --refresh it installed correctly.
        let venv_dir = venv_python
            .parent() // bin/ or Scripts/
            .and_then(Path::parent); // the venv root itself
        match self {
            Self::Uv { executable, .. } => {
                pip_install_uv(executable, venv_python, install_args, cwd, mode, venv_dir)
            }
            Self::Pip { .. } => pip_install_pip(venv_python, install_args, cwd, venv_dir),
        }
    }
}

fn pip_install_uv(
    uv_executable: &Path,
    venv_python: &Path,
    install_args: &[String],
    cwd: &Path,
    mode: &str,
    venv_dir: Option<&Path>,
) -> Result<std::process::ExitStatus, Box<dyn std::error::Error>> {
    let mut command = std::process::Command::new(uv_executable);
    command.args(["pip", "install", "--system-certs", "--refresh"]);
    match venv_dir {
        Some(venv_dir) => {
            command.env("VIRTUAL_ENV", venv_dir);
        }
        // Should never happen (venv_python always has bin/../ as parent),
        // but fall back to --python rather than letting uv guess with no
        // target at all.
        None => {
            command.arg("--python").arg(venv_python);
        }
    }
    if mode == "relaxed" || mode == "auto" {
        for host in ResolvedPythonBackend::PYPI_HOSTS {
            command.arg("--allow-insecure-host").arg(host);
        }
    }
    messages::verbose(&format!(
        "Running: VIRTUAL_ENV={} uv pip install --system-certs --refresh {}",
        venv_dir
            .map(|d| d.display().to_string())
            .unwrap_or_default(),
        install_args.join(" ")
    ));
    command
        .args(install_args)
        .current_dir(cwd)
        .status()
        .map_err(|e| -> Box<dyn std::error::Error> {
            format!(
                "Could not finish setting up Python packages: failed to execute uv: {}",
                e
            )
            .into()
        })
}

fn pip_install_pip(
    venv_python: &Path,
    install_args: &[String],
    cwd: &Path,
    venv_dir: Option<&Path>,
) -> Result<std::process::ExitStatus, Box<dyn std::error::Error>> {
    messages::verbose(&format!(
        "Running: {} -m pip install {}",
        venv_python.display(),
        install_args.join(" ")
    ));
    let mut command = std::process::Command::new(venv_python);
    if let Some(venv_dir) = venv_dir {
        command.env("VIRTUAL_ENV", venv_dir);
    }
    command
        .args(["-m", "pip", "install"])
        .arg("--trusted-host")
        .arg(ResolvedPythonBackend::PYPI_HOSTS[0])
        .arg("--trusted-host")
        .arg(ResolvedPythonBackend::PYPI_HOSTS[1])
        .arg("--trusted-host")
        .arg(ResolvedPythonBackend::PYPI_HOSTS[2])
        .args(install_args)
        .current_dir(cwd)
        .status()
        .map_err(|e| -> Box<dyn std::error::Error> {
            format!(
                "Could not finish setting up Python packages: failed to execute pip: {}",
                e
            )
            .into()
        })
}

const PYTHON_ENVIRONMENT_STATE_FILE: &str = ".cim-python-environment.yml";
const PYTHON_ENVIRONMENT_INVALID_FILE: &str = ".cim-python-environment.invalid";
pub(crate) const DOCS_VENV_PATH: &str = ".cim/docs/.venv";

#[derive(Debug, Clone, PartialEq, Eq)]
struct PythonRuntimeFacts {
    version: String,
    implementation_tag: String,
    os: String,
    architecture: String,
}

fn read_python_runtime_facts(
    python: &Path,
) -> Result<PythonRuntimeFacts, Box<dyn std::error::Error>> {
    let script = r#"
import platform
import sys
version = f"{sys.version_info.major}.{sys.version_info.minor}.{sys.version_info.micro}"
if sys.version_info.releaselevel != "final":
    tags = {"alpha": "a", "beta": "b", "candidate": "rc"}
    version += tags[sys.version_info.releaselevel] + str(sys.version_info.serial)
print("cim-python-version=" + version)
print("cim-python-implementation=" + (sys.implementation.cache_tag or sys.implementation.name))
print("cim-python-os=" + platform.system())
print("cim-python-architecture=" + platform.machine())
"#;
    let output = std::process::Command::new(python)
        .args(["-c", script])
        .output()?;
    if !output.status.success() {
        return Err(format!(
            "Failed to query Python interpreter {}: {}",
            python.display(),
            process_output_details(&output)
        )
        .into());
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let value = |prefix: &str| {
        stdout
            .lines()
            .find_map(|line| line.strip_prefix(prefix))
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    };
    Ok(PythonRuntimeFacts {
        version: value("cim-python-version=")
            .ok_or("Python interpreter did not report its version")?,
        implementation_tag: value("cim-python-implementation=")
            .ok_or("Python interpreter did not report its implementation")?,
        os: value("cim-python-os=")
            .ok_or("Python interpreter did not report its operating system")?,
        architecture: value("cim-python-architecture=")
            .ok_or("Python interpreter did not report its architecture")?,
    })
}

fn build_python_environment_plan(
    scope: PythonEnvironmentScope,
    environment_path: PathBuf,
    requested_version: Option<&str>,
    requested_backend: config::PythonBackend,
    selected_profiles: &[String],
    dependencies: DependencyPlan,
    search_path: Option<&Path>,
) -> Result<(ResolvedPythonBackend, PythonEnvironmentPlan), Box<dyn std::error::Error>> {
    let backend =
        ResolvedPythonBackend::resolve(requested_backend, requested_version, search_path)?;
    let facts = read_python_runtime_facts(backend.interpreter())?;
    if let Some(requested) = requested_version {
        if !python_version_matches(&facts.version, requested)? {
            return Err(format!(
                "Resolved interpreter {} has Python {}, but {} was requested",
                backend.interpreter().display(),
                facts.version,
                requested
            )
            .into());
        }
    }
    let runtime = ResolvedPythonRuntime::from_effective_backend(
        backend.effective_backend(),
        facts.version,
        facts.implementation_tag,
        facts.os,
        facts.architecture,
        backend.interpreter(),
    );
    let plan = PythonEnvironmentRequest::new(
        scope,
        environment_path.clone(),
        requested_version.map(str::to_owned),
        requested_backend,
        runtime,
        selected_profiles.iter().cloned(),
        dependencies,
    )
    .plan();
    Ok((backend, plan))
}

fn mirror_environment_plan(
    mirror_path: &Path,
    requested_version: Option<&str>,
    requested_backend: config::PythonBackend,
    selected_profiles: &[String],
    dependencies: DependencyPlan,
    search_path: Option<&Path>,
) -> Result<(ResolvedPythonBackend, PythonEnvironmentPlan), Box<dyn std::error::Error>> {
    let provisional_path = mirror_path.join(".venvs").join("pending");
    let (backend, provisional) = build_python_environment_plan(
        PythonEnvironmentScope::Mirror,
        provisional_path,
        requested_version,
        requested_backend,
        selected_profiles,
        dependencies,
        search_path,
    )?;
    let mirror_venv_path = mirror_venv_dir_for_plan(mirror_path, &provisional);
    let plan = PythonEnvironmentRequest::new(
        PythonEnvironmentScope::Mirror,
        mirror_venv_path,
        requested_version.map(str::to_owned),
        requested_backend,
        provisional.resolved_runtime().clone(),
        selected_profiles.iter().cloned(),
        provisional.dependencies().clone(),
    )
    .plan();
    Ok((backend, plan))
}

fn mirror_venv_dir_for_plan(mirror_path: &Path, plan: &PythonEnvironmentPlan) -> PathBuf {
    match plan.requested_python_version() {
        Some(version) => mirror_path.join(".venvs").join(format!(
            "python-{}-{}",
            version.replace('.', "-"),
            plan.identity().fingerprint()
        )),
        None => mirror_path.join(".venv"),
    }
}

fn environment_state_path(venv_dir: &Path) -> PathBuf {
    venv_dir.join(PYTHON_ENVIRONMENT_STATE_FILE)
}

fn read_environment_state(
    venv_dir: &Path,
) -> Result<Option<PythonEnvironmentState>, Box<dyn std::error::Error>> {
    match std::fs::read_to_string(environment_state_path(venv_dir)) {
        Ok(serialized) => PythonEnvironmentState::from_yaml(&serialized)
            .map(Some)
            .map_err(|error| {
                format!(
                    "Virtual environment at {} has invalid Python environment state: {}",
                    venv_dir.display(),
                    error
                )
                .into()
            }),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!(
            "Failed to read Python environment state at {}: {}",
            venv_dir.display(),
            error
        )
        .into()),
    }
}

fn write_environment_state(
    venv_dir: &Path,
    plan: &PythonEnvironmentPlan,
) -> Result<(), Box<dyn std::error::Error>> {
    let serialized = plan.state().to_yaml()?;
    let state_path = environment_state_path(venv_dir);
    let temporary_path = venv_dir.join(format!(
        ".cim-python-environment-{}.tmp",
        std::process::id()
    ));
    std::fs::write(&temporary_path, serialized)?;
    if let Err(error) =
        PublishedPath::publish(&temporary_path, &state_path).and_then(|state| state.commit())
    {
        let _ = std::fs::remove_file(&temporary_path);
        return Err(format!(
            "Failed to publish Python environment state at {}: {}",
            state_path.display(),
            error
        )
        .into());
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExistingEnvironmentDisposition {
    MissingOrBroken,
    Matching,
    LegacyCompatible,
}

fn uses_legacy_shared_environment(plan: &PythonEnvironmentPlan) -> bool {
    plan.scope() == PythonEnvironmentScope::Mirror && plan.requested_python_version().is_none()
}

fn inspect_existing_environment(
    plan: &PythonEnvironmentPlan,
    force: bool,
) -> Result<ExistingEnvironmentDisposition, Box<dyn std::error::Error>> {
    let environment_path = plan.environment_path();
    if std::fs::symlink_metadata(environment_path).is_err() {
        return Ok(ExistingEnvironmentDisposition::MissingOrBroken);
    }
    match std::fs::read_to_string(environment_path.join(PYTHON_ENVIRONMENT_INVALID_FILE)) {
        Ok(_) => return Ok(ExistingEnvironmentDisposition::MissingOrBroken),
        Err(error) if error.kind() != io::ErrorKind::NotFound => {
            return Err(format!(
                "Failed to inspect invalidated Python environment marker at {}: {}",
                environment_path.display(),
                error
            )
            .into())
        }
        Err(_) => {}
    }

    let state = match read_environment_state(environment_path) {
        Ok(state) => state,
        Err(error) if !force => {
            return Err(format!(
                "{} Use --force to replace the environment and state explicitly.",
                error
            )
            .into())
        }
        Err(_) => return Ok(ExistingEnvironmentDisposition::MissingOrBroken),
    };
    let has_state = state.is_some();
    if let Some(state) = state {
        if !plan.matches_state(&state) {
            if uses_legacy_shared_environment(plan) {
                // Preserve the historical aggregate semantics of the one unpinned
                // shared environment, but continue validating its runtime below.
            } else if force {
                return Ok(ExistingEnvironmentDisposition::MissingOrBroken);
            } else {
                return Err(format!(
                    "Virtual environment at {} has a different Python environment identity \
                     (runtime, backend, profiles, or dependencies). Use --force to replace it.",
                    environment_path.display()
                )
                .into());
            }
        }
    }

    if !dsdk_cli::workspace::venv_is_deeply_functional(environment_path) {
        return Ok(ExistingEnvironmentDisposition::MissingOrBroken);
    }
    let python = get_venv_python_path(environment_path);
    let actual = match read_python_runtime_facts(&python) {
        Ok(actual) => actual,
        Err(_) => return Ok(ExistingEnvironmentDisposition::MissingOrBroken),
    };
    let runtime = plan.resolved_runtime();
    if actual.version != runtime.actual_python_version()
        || !actual
            .implementation_tag
            .eq_ignore_ascii_case(runtime.implementation_tag())
        || !actual.os.eq_ignore_ascii_case(runtime.os())
        || !actual
            .architecture
            .eq_ignore_ascii_case(runtime.architecture())
    {
        if force {
            return Ok(ExistingEnvironmentDisposition::MissingOrBroken);
        }
        return Err(format!(
            "Virtual environment at {} uses {} {} on {}/{}, but the resolved plan uses {} {} \
             on {}/{}. Use --force to replace it.",
            environment_path.display(),
            actual.implementation_tag,
            actual.version,
            actual.os,
            actual.architecture,
            runtime.implementation_tag(),
            runtime.actual_python_version(),
            runtime.os(),
            runtime.architecture()
        )
        .into());
    }

    if has_state && !uses_legacy_shared_environment(plan) {
        Ok(ExistingEnvironmentDisposition::Matching)
    } else {
        Ok(ExistingEnvironmentDisposition::LegacyCompatible)
    }
}

fn sibling_path(path: &Path, role: &str) -> PathBuf {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "python-environment".to_string());
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    path.with_file_name(format!(
        ".{}.cim-{}-{}-{}",
        name,
        role,
        std::process::id(),
        nonce
    ))
}

fn remove_path(path: &Path) -> io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_dir() => std::fs::remove_dir_all(path),
        Ok(_) => std::fs::remove_file(path),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

#[derive(Debug)]
struct PublishedPath {
    target: PathBuf,
    backup: PathBuf,
    had_existing: bool,
    active: bool,
}

impl PublishedPath {
    fn begin_at(target: &Path) -> Result<Self, Box<dyn std::error::Error>> {
        let backup = sibling_path(target, "backup");
        let had_existing = std::fs::symlink_metadata(target).is_ok();
        if had_existing {
            std::fs::rename(target, &backup).map_err(|error| {
                format!(
                    "Failed to retain existing path {} before replacement: {}",
                    target.display(),
                    error
                )
            })?;
        }
        Ok(Self {
            target: target.to_path_buf(),
            backup,
            had_existing,
            active: true,
        })
    }

    fn publish(staged: &Path, target: &Path) -> Result<Self, Box<dyn std::error::Error>> {
        Self::publish_with(staged, target, |source, destination| {
            std::fs::rename(source, destination)
        })
    }

    fn publish_with(
        staged: &Path,
        target: &Path,
        mut rename: impl FnMut(&Path, &Path) -> io::Result<()>,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let backup = sibling_path(target, "backup");
        let had_existing = std::fs::symlink_metadata(target).is_ok();
        if had_existing {
            rename(target, &backup).map_err(|error| {
                format!(
                    "Failed to retain existing path {} before publication: {}",
                    target.display(),
                    error
                )
            })?;
        }
        if let Err(error) = rename(staged, target) {
            if had_existing {
                if let Err(rollback_error) = std::fs::rename(&backup, target) {
                    return Err(format!(
                        "Failed to publish {} at {}: {}; rollback also failed: {}",
                        staged.display(),
                        target.display(),
                        error,
                        rollback_error
                    )
                    .into());
                }
            }
            return Err(format!(
                "Failed to publish {} at {}: {}",
                staged.display(),
                target.display(),
                error
            )
            .into());
        }
        Ok(Self {
            target: target.to_path_buf(),
            backup,
            had_existing,
            active: true,
        })
    }

    fn commit(mut self) -> Result<(), Box<dyn std::error::Error>> {
        self.active = false;
        if self.had_existing {
            if let Err(error) = remove_path(&self.backup) {
                messages::info(&format!(
                    "Note: could not remove superseded Python environment at {}: {}",
                    self.backup.display(),
                    error
                ));
            }
        }
        Ok(())
    }

    fn rollback(mut self) -> Result<(), Box<dyn std::error::Error>> {
        if !self.active {
            return Ok(());
        }
        remove_path(&self.target)?;
        if self.had_existing {
            std::fs::rename(&self.backup, &self.target)?;
        }
        self.active = false;
        Ok(())
    }
}

fn verify_planned_environment(
    venv_dir: &Path,
    plan: &PythonEnvironmentPlan,
) -> Result<(), Box<dyn std::error::Error>> {
    let actual = read_python_runtime_facts(&get_venv_python_path(venv_dir))?;
    let expected = plan.resolved_runtime();
    if actual.version != expected.actual_python_version()
        || !actual
            .implementation_tag
            .eq_ignore_ascii_case(expected.implementation_tag())
        || !actual.os.eq_ignore_ascii_case(expected.os())
        || !actual
            .architecture
            .eq_ignore_ascii_case(expected.architecture())
    {
        return Err(format!(
            "Created virtual environment at {} uses {} {} on {}/{}, but the resolved \
             interpreter is {} {} on {}/{}",
            venv_dir.display(),
            actual.implementation_tag,
            actual.version,
            actual.os,
            actual.architecture,
            expected.implementation_tag(),
            expected.actual_python_version(),
            expected.os(),
            expected.architecture()
        )
        .into());
    }
    Ok(())
}

fn validate_in_place_environment(
    venv_dir: &Path,
    validate_dependencies: &dyn Fn() -> Result<(), Box<dyn std::error::Error>>,
) -> Result<(), Box<dyn std::error::Error>> {
    let Err(validation_error) = validate_dependencies() else {
        return Ok(());
    };

    let state_path = environment_state_path(venv_dir);
    let invalidation_result = match std::fs::remove_file(&state_path) {
        Ok(()) => "The stale environment state was removed".to_string(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            "No environment state remains".to_string()
        }
        Err(error) => format!(
            "The stale environment state could not be removed from {}: {}",
            state_path.display(),
            error
        ),
    };
    let marker_result =
        match std::fs::write(venv_dir.join(PYTHON_ENVIRONMENT_INVALID_FILE), "invalid\n") {
            Ok(()) => "The environment is marked for staged replacement".to_string(),
            Err(error) => format!(
                "The invalid environment marker could not be written: {}",
                error
            ),
        };
    Err(format!(
        "Python dependency inputs changed after packages were installed into {}: {}. {}. {}.",
        venv_dir.display(),
        validation_error,
        invalidation_result,
        marker_result
    )
    .into())
}

fn prepare_complete_environment(
    backend: &ResolvedPythonBackend,
    plan: &PythonEnvironmentPlan,
    install_args: &[String],
    cwd: &Path,
    cert_validation: Option<&str>,
    validate_dependencies: &dyn Fn() -> Result<(), Box<dyn std::error::Error>>,
) -> Result<PublishedPath, Box<dyn std::error::Error>> {
    let target = plan.environment_path();
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let publication = PublishedPath::begin_at(target)?;
    let result = (|| {
        backend.create_venv(target)?;
        verify_planned_environment(target, plan)?;
        if !install_args.is_empty() {
            let staged_python = get_venv_python_path(target);
            run_pip_install_with_backend(
                backend,
                &staged_python,
                install_args,
                cwd,
                cert_validation,
            )?;
        }
        validate_dependencies()?;
        write_environment_state(target, plan)?;
        Ok(())
    })();
    if let Err(error) = result {
        return match publication.rollback() {
            Ok(()) => Err(error),
            Err(rollback_error) => Err(format!(
                "{}; restoring the previous Python environment also failed: {}",
                error, rollback_error
            )
            .into()),
        };
    }
    Ok(publication)
}

fn update_direct_environment(
    backend: &ResolvedPythonBackend,
    plan: &PythonEnvironmentPlan,
    install_args: &[String],
    cwd: &Path,
    cert_validation: Option<&str>,
    force: bool,
    validate_dependencies: impl Fn() -> Result<(), Box<dyn std::error::Error>>,
) -> Result<(), Box<dyn std::error::Error>> {
    let _lock = crate::venv_lock::MirrorLock::acquire_entry(plan.environment_path())?;
    let disposition = inspect_existing_environment(plan, force)?;
    if !force {
        match disposition {
            ExistingEnvironmentDisposition::Matching => {
                if !install_args.is_empty() {
                    run_pip_install_with_backend(
                        backend,
                        &get_venv_python_path(plan.environment_path()),
                        install_args,
                        cwd,
                        cert_validation,
                    )?;
                }
                validate_in_place_environment(plan.environment_path(), &validate_dependencies)?;
                return Ok(());
            }
            ExistingEnvironmentDisposition::LegacyCompatible => {
                if !install_args.is_empty() {
                    run_pip_install_with_backend(
                        backend,
                        &get_venv_python_path(plan.environment_path()),
                        install_args,
                        cwd,
                        cert_validation,
                    )?;
                }
                validate_in_place_environment(plan.environment_path(), &validate_dependencies)?;
                if !uses_legacy_shared_environment(plan) {
                    write_environment_state(plan.environment_path(), plan)?;
                }
                return Ok(());
            }
            ExistingEnvironmentDisposition::MissingOrBroken => {}
        }
    }

    prepare_complete_environment(
        backend,
        plan,
        install_args,
        cwd,
        cert_validation,
        &validate_dependencies,
    )?
    .commit()
}

#[cfg(unix)]
fn create_directory_symlink(target: &Path, link: &Path) -> Result<(), Box<dyn std::error::Error>> {
    std::os::unix::fs::symlink(target, link)?;
    Ok(())
}

#[cfg(windows)]
fn create_directory_symlink(target: &Path, link: &Path) -> Result<(), Box<dyn std::error::Error>> {
    std::os::windows::fs::symlink_dir(target, link)?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn update_symlink_environment(
    workspace_link: &Path,
    backend: &ResolvedPythonBackend,
    plan: &PythonEnvironmentPlan,
    install_args: &[String],
    cwd: &Path,
    cert_validation: Option<&str>,
    force: bool,
    validate_dependencies: impl Fn() -> Result<(), Box<dyn std::error::Error>>,
) -> Result<(), Box<dyn std::error::Error>> {
    let environment_path = plan.environment_path();
    let _environment_lock = crate::venv_lock::MirrorLock::acquire(environment_path)?;
    let _workspace_lock = crate::venv_lock::MirrorLock::acquire_entry(workspace_link)?;

    let mut replace_link = true;
    match std::fs::symlink_metadata(workspace_link) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            let targets_expected = symlink_targets(workspace_link, environment_path)?;
            if !targets_expected {
                if !force {
                    return Err(format!(
                        "{} points at a different shared environment than this plan requires \
                         ({}). Use --force to switch it explicitly.",
                        workspace_link.display(),
                        environment_path.display()
                    )
                    .into());
                }
            } else {
                replace_link = force;
            }
        }
        Ok(_) if !force => {
            return Err(format!(
                "{} exists but is not a symlink. Use --force to replace it explicitly.",
                workspace_link.display()
            )
            .into());
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }

    let disposition = inspect_existing_environment(plan, force)?;
    let mut environment_publication = None;
    if force || disposition == ExistingEnvironmentDisposition::MissingOrBroken {
        let publication = prepare_complete_environment(
            backend,
            plan,
            install_args,
            cwd,
            cert_validation,
            &validate_dependencies,
        )?;
        environment_publication = Some(publication);
    } else if disposition == ExistingEnvironmentDisposition::LegacyCompatible {
        if !install_args.is_empty() {
            run_pip_install_with_backend(
                backend,
                &get_venv_python_path(environment_path),
                install_args,
                cwd,
                cert_validation,
            )?;
        }
        validate_in_place_environment(environment_path, &validate_dependencies)?;
        if !uses_legacy_shared_environment(plan) {
            write_environment_state(environment_path, plan)?;
        }
    } else {
        if !install_args.is_empty() {
            run_pip_install_with_backend(
                backend,
                &get_venv_python_path(environment_path),
                install_args,
                cwd,
                cert_validation,
            )?;
        }
        validate_in_place_environment(environment_path, &validate_dependencies)?;
    }

    let mut link_publication = None;
    if replace_link {
        if let Some(parent) = workspace_link.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let staged_link = sibling_path(workspace_link, "link-staging");
        if let Err(error) = create_directory_symlink(environment_path, &staged_link) {
            if let Some(publication) = environment_publication {
                let _ = publication.rollback();
            }
            return Err(error);
        }
        match PublishedPath::publish(&staged_link, workspace_link) {
            Ok(publication) => link_publication = Some(publication),
            Err(error) => {
                let _ = remove_path(&staged_link);
                if let Some(publication) = environment_publication {
                    let _ = publication.rollback();
                }
                return Err(error);
            }
        }
    }

    if let Some(publication) = link_publication {
        publication.commit()?;
    }
    if let Some(publication) = environment_publication {
        publication.commit()?;
    }
    Ok(())
}

/// Rewrite `pyvenv.cfg`'s `home = ` line to `new_home`, if present. Best
/// effort only: failing to update it doesn't break anything cim itself
/// reads, it would just leave the file slightly inconsistent with the
/// freshly relinked interpreter for external tooling that inspects it.
fn rewrite_pyvenv_cfg_home(venv_dir: &Path, new_home: &Path) {
    let cfg_path = venv_dir.join("pyvenv.cfg");
    let Ok(contents) = std::fs::read_to_string(&cfg_path) else {
        return;
    };
    let rewritten = contents
        .lines()
        .map(|line| match line.split_once('=') {
            Some((key, _)) if key.trim() == "home" => format!("home = {}", new_home.display()),
            _ => line.to_string(),
        })
        .collect::<Vec<_>>()
        .join("\n");
    if let Err(e) = std::fs::write(&cfg_path, rewritten + "\n") {
        messages::verbose(&format!(
            "In-place repair: failed to update pyvenv.cfg: {}",
            e
        ));
    }
}

/// Detect if we're running in a container environment
pub(crate) fn is_container_environment() -> bool {
    // Check for common container indicators
    std::path::Path::new("/.dockerenv").exists()
        || std::env::var("container").is_ok()
        || std::fs::read_to_string("/proc/1/cgroup")
            .map(|content| content.contains("docker") || content.contains("containerd"))
            .unwrap_or(false)
}

/// Ensure documentation dependencies are available in virtual environment
pub(crate) fn ensure_docs_dependencies(
    workspace_path: &Path,
    _direnv_cfg: Option<&config::DirenvConfig>,
    python_version: Option<&str>,
    python_backend: config::PythonBackend,
) -> Result<(), Box<dyn std::error::Error>> {
    let dependency_files =
        dsdk_cli::workspace::discover_dependency_files(workspace_path, PYTHON_DEPS_FILE);
    let resolved = if dependency_files.is_empty() {
        messages::status("No python-dependencies.yml found; using CIM documentation defaults");
        let packages = vec![
            "sphinx".to_string(),
            "sphinx-rtd-theme".to_string(),
            "myst-parser".to_string(),
            "sphinx-autobuild".to_string(),
        ];
        ResolvedWorkspaceDependencies {
            dependency_plan: DependencyPlan::from_packages(packages.iter().cloned()),
            selected_profile_labels: vec!["docs from CIM defaults".to_string()],
            source_labels: vec!["CIM documentation defaults".to_string()],
            packages,
            requirements_files: Vec::new(),
            has_editable_local_sources: false,
            resolution: WorkspaceDependencyResolution::Immutable,
        }
    } else {
        resolve_workspace_docs_dependencies(workspace_path, &dependency_files)?
    };

    let mirror_path = resolve_mirror(None);
    let docs_direnv = config::DirenvConfig {
        used: true,
        venv_path: Some(DOCS_VENV_PATH.to_string()),
    };
    install_resolved_workspace_dependencies(
        workspace_path,
        &PipInstallOptions {
            force: false,
            symlink: false,
            profile_override: None,
            mirror_path: &mirror_path,
            direnv_cfg: Some(&docs_direnv),
            python_version,
            python_backend,
            cert_validation: None,
        },
        &resolved,
    )
}

fn run_pip_install_with_backend(
    backend: &ResolvedPythonBackend,
    venv_python: &Path,
    install_args: &[String],
    cwd: &Path,
    cert_validation: Option<&str>,
) -> Result<(), Box<dyn std::error::Error>> {
    let (mode, show_warning) = config::get_cert_validation_mode(cert_validation);
    if show_warning {
        messages::info(&format!(
            "cert_validation = \"{}\" (from ~/.config/cim/config.toml) relaxes TLS verification for Python package installs.",
            mode
        ));
    }

    let status = backend.pip_install(venv_python, install_args, cwd, &mode)?;

    if !status.success() {
        return Err(format!(
            "Could not finish setting up Python packages: installation failed with exit code: {}",
            status
        )
        .into());
    }

    Ok(())
}

fn validate_requirement_graph_plan(
    workspace_path: &Path,
    requirements: &[String],
    plan: &PythonEnvironmentPlan,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut current_plan = DependencyPlan::default();
    fingerprint_requirement_graph(workspace_path, requirements, &mut current_plan)?;
    let planned_fingerprint = plan.dependencies().fingerprint();
    let current_fingerprint = current_plan.fingerprint();
    if current_fingerprint != planned_fingerprint {
        return Err(format!(
            "Python requirement graph fingerprint changed from {} to {}",
            planned_fingerprint, current_fingerprint
        )
        .into());
    }
    Ok(())
}

/// Create (or reuse) an isolated virtual environment for a single git and
/// install its `requirements.txt` files into it.
///
/// The venv lives at `<workspace>/.cim/<git-name>/.venv` (see
/// [`dsdk_cli::workspace::git_venv_path`]). Requirement paths are resolved
/// relative to the git's own checkout directory (`<workspace>/<git-name>`), so
/// `python-deps: scripts/requirements.txt` refers to the file inside that
/// repository. With `force`, an existing venv is recreated.
pub(crate) fn install_git_python_deps(
    workspace_path: &Path,
    git_name: &str,
    requirements: &[String],
    force: bool,
    python_version: Option<&str>,
    python_backend: config::PythonBackend,
    cert_validation: Option<&str>,
) -> Result<(), Box<dyn std::error::Error>> {
    install_git_python_deps_with_backend(
        workspace_path,
        git_name,
        requirements,
        force,
        python_version,
        python_backend,
        cert_validation,
    )
}

fn install_git_python_deps_with_backend(
    workspace_path: &Path,
    git_name: &str,
    requirements: &[String],
    force: bool,
    python_version: Option<&str>,
    python_backend: config::PythonBackend,
    cert_validation: Option<&str>,
) -> Result<(), Box<dyn std::error::Error>> {
    if requirements.is_empty() {
        return Ok(());
    }

    let git_checkout = workspace_path.join(git_name);
    let mut dependency_plan = DependencyPlan::default();
    let (requirements_files, _) =
        fingerprint_requirement_graph(&git_checkout, requirements, &mut dependency_plan)?;
    let mut install_args = Vec::with_capacity(requirements_files.len() * 2);
    for requirements_file in requirements_files {
        install_args.push("-r".to_string());
        install_args.push(requirements_file.to_string_lossy().into_owned());
    }
    let venv_path = dsdk_cli::workspace::git_venv_path(workspace_path, git_name);
    let selected_profiles = vec![format!("repository:{}", git_name)];
    let (backend, plan) = build_python_environment_plan(
        PythonEnvironmentScope::Repository,
        venv_path.clone(),
        python_version,
        python_backend,
        &selected_profiles,
        dependency_plan,
        Some(workspace_path),
    )?;
    messages::verbose(&format!(
        "Installing Python requirements for '{}' into {}",
        git_name,
        venv_path.display()
    ));
    update_direct_environment(
        &backend,
        &plan,
        &install_args,
        workspace_path,
        cert_validation,
        force,
        || validate_requirement_graph_plan(&git_checkout, requirements, &plan),
    )?;

    messages::verbose(&format!(
        "Successfully installed Python requirements for '{}'",
        git_name
    ));
    Ok(())
}

/// List available Python dependency profiles
pub(crate) fn list_available_profiles(python_deps_path: &Path) {
    match config::load_python_dependencies(python_deps_path) {
        Ok(python_deps) => {
            messages::status("Available Python dependency profiles in this workspace:\n");

            // Sort profiles for consistent output
            let mut profile_names: Vec<_> = python_deps.profiles.keys().collect();
            profile_names.sort();

            for profile_name in profile_names {
                if let Some(profile) = python_deps.profiles.get(profile_name) {
                    let is_default = profile_name == &python_deps.default;
                    let default_marker = if is_default { " (default)" } else { "" };

                    messages::status(&format!("  {}{}", profile_name, default_marker));

                    if profile.packages.is_empty() {
                        messages::status("    No packages");
                    } else {
                        messages::status(&format!("    Packages: {}", profile.packages.join(", ")));
                    }
                    messages::status("");
                }
            }

            messages::status("Usage:");
            messages::status(&format!(
                "  cim install pip                   # Use default profile ({})",
                python_deps.default
            ));
            messages::status("  cim install pip -p <PROFILE>      # Use specific profile");
            messages::status(
                "  cim install pip -p dev,docs       # Use multiple profiles (comma-separated)",
            );
        }
        Err(e) => {
            messages::error(&format!("Error loading python-dependencies.yml: {}", e));
        }
    }
}

/// Shared options for installing Python packages into a workspace's (or
/// the mirror's) virtual environment, grouped to keep
/// `install_pip_from_workspace`/`install_python_packages_from_file` from
/// each needing a long list of positional parameters.
pub(crate) struct PipInstallOptions<'a> {
    pub(crate) force: bool,
    pub(crate) symlink: bool,
    pub(crate) profile_override: Option<&'a str>,
    pub(crate) mirror_path: &'a Path,
    pub(crate) direnv_cfg: Option<&'a config::DirenvConfig>,
    pub(crate) python_version: Option<&'a str>,
    pub(crate) python_backend: config::PythonBackend,
    pub(crate) cert_validation: Option<&'a str>,
}

/// Fully validated Python dependency inputs for a workspace installation.
#[derive(Debug)]
struct ResolvedWorkspaceDependencies {
    dependency_plan: DependencyPlan,
    selected_profile_labels: Vec<String>,
    source_labels: Vec<String>,
    packages: Vec<String>,
    requirements_files: Vec<PathBuf>,
    has_editable_local_sources: bool,
    resolution: WorkspaceDependencyResolution,
}

#[derive(Debug)]
enum WorkspaceDependencyResolution {
    Immutable,
    Files {
        paths: Vec<PathBuf>,
        profile_policy: DependencyProfilePolicy,
    },
}

impl ResolvedWorkspaceDependencies {
    fn empty() -> Self {
        Self {
            dependency_plan: DependencyPlan::default(),
            selected_profile_labels: Vec::new(),
            source_labels: Vec::new(),
            packages: Vec::new(),
            requirements_files: Vec::new(),
            has_editable_local_sources: false,
            resolution: WorkspaceDependencyResolution::Immutable,
        }
    }

    fn is_shareable(&self) -> bool {
        !self.has_editable_local_sources
    }

    fn reject_unshareable_symlink(&self) -> Result<(), Box<dyn std::error::Error>> {
        if self.is_shareable() {
            return Ok(());
        }

        Err(
            "Python dependencies include editable local sources, which cannot be shared \
             between workspaces. Run `cim install pip --force` without `--symlink` to use a \
             direct workspace environment."
                .into(),
        )
    }

    fn validate_environment_plan(
        &self,
        workspace_path: &Path,
        plan: &PythonEnvironmentPlan,
    ) -> Result<(), Box<dyn std::error::Error>> {
        match &self.resolution {
            WorkspaceDependencyResolution::Immutable => {
                self.validate_environment_plan_against_current(plan)
            }
            WorkspaceDependencyResolution::Files {
                paths,
                profile_policy,
            } => resolve_workspace_dependencies_with_policy(
                workspace_path,
                paths,
                profile_policy.clone(),
            )?
            .validate_environment_plan_against_current(plan),
        }
    }

    fn validate_environment_plan_against_current(
        &self,
        plan: &PythonEnvironmentPlan,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let planned_fingerprint = plan.dependencies().fingerprint();
        let current_fingerprint = self.dependency_plan.fingerprint();
        if current_fingerprint != planned_fingerprint {
            return Err(format!(
                "Python dependency fingerprint changed from {} to {}",
                planned_fingerprint, current_fingerprint
            )
            .into());
        }
        if self.selected_profile_labels != plan.selected_profiles() {
            return Err(format!(
                "Python dependency profiles changed from [{}] to [{}]",
                plan.selected_profiles().join(", "),
                self.selected_profile_labels.join(", ")
            )
            .into());
        }
        Ok(())
    }
}

/// Install Python packages from one python-dependencies.yml file.
pub(crate) fn install_python_packages_from_file(
    python_deps_path: &Path,
    workspace_path: &Path,
    opts: &PipInstallOptions,
) -> Result<(), Box<dyn std::error::Error>> {
    let resolved = resolve_workspace_dependencies(
        workspace_path,
        &[python_deps_path.to_path_buf()],
        opts.profile_override,
    )?;
    install_resolved_workspace_dependencies(workspace_path, opts, &resolved)
}

/// Determine which profiles to use: command-line override or the config's
/// own default. Supports comma-separated overrides like "dev,docs".
#[derive(Debug, Clone)]
enum DependencyProfilePolicy {
    Standard(Option<String>),
    DocsPreferred,
}

fn resolve_profile_names(
    python_deps: &config::PythonDependencies,
    policy: &DependencyProfilePolicy,
) -> Vec<String> {
    match policy {
        DependencyProfilePolicy::Standard(Some(override_str)) => override_str
            .split(',')
            .map(|profile| profile.trim().to_string())
            .collect(),
        DependencyProfilePolicy::Standard(None) => vec![python_deps.default.clone()],
        DependencyProfilePolicy::DocsPreferred => {
            vec![if python_deps.profiles.contains_key("docs") {
                "docs".to_string()
            } else {
                python_deps.default.clone()
            }]
        }
    }
}

/// Return every missing profile so callers can report all invalid selections
/// across a workspace's dependency files at once.
fn missing_profiles(
    python_deps: &config::PythonDependencies,
    profile_names: &[String],
) -> Vec<String> {
    profile_names
        .iter()
        .filter(|name| !python_deps.profiles.contains_key(name.as_str()))
        .cloned()
        .collect()
}

fn dependency_source_label(workspace_path: &Path, dependency_path: &Path) -> String {
    if let Ok(relative) = dependency_path.strip_prefix(workspace_path) {
        return relative.to_string_lossy().replace('\\', "/");
    }
    dependency_path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "<python-dependency-source>".to_string())
}

fn selected_profiles_label(source: &str, profile_names: &[String]) -> String {
    format!("{} from {}", profile_names.join(","), source)
}

fn push_error(errors: &mut Vec<String>, source: &str, error: impl std::fmt::Display) {
    errors.push(format!("{}: {}", source, error));
}

/// Load, select, and validate all workspace Python dependency inputs without
/// touching the virtual environment. Every requirement-file node in the local
/// include graph is fingerprinted before this function returns.
fn resolve_workspace_dependencies(
    workspace_path: &Path,
    python_deps_files: &[PathBuf],
    profile_override: Option<&str>,
) -> Result<ResolvedWorkspaceDependencies, Box<dyn std::error::Error>> {
    resolve_workspace_dependencies_with_policy(
        workspace_path,
        python_deps_files,
        DependencyProfilePolicy::Standard(profile_override.map(str::to_owned)),
    )
}

fn resolve_workspace_docs_dependencies(
    workspace_path: &Path,
    python_deps_files: &[PathBuf],
) -> Result<ResolvedWorkspaceDependencies, Box<dyn std::error::Error>> {
    resolve_workspace_dependencies_with_policy(
        workspace_path,
        python_deps_files,
        DependencyProfilePolicy::DocsPreferred,
    )
}

fn resolve_workspace_dependencies_with_policy(
    workspace_path: &Path,
    python_deps_files: &[PathBuf],
    profile_policy: DependencyProfilePolicy,
) -> Result<ResolvedWorkspaceDependencies, Box<dyn std::error::Error>> {
    let mut loaded = Vec::with_capacity(python_deps_files.len());
    let mut resolution_errors = Vec::new();

    for path in python_deps_files {
        let source = dependency_source_label(workspace_path, path);
        match config::load_python_dependencies(path) {
            Ok(dependencies) => loaded.push((source, dependencies)),
            Err(error) => push_error(&mut resolution_errors, &source, error),
        }
    }

    let mut packages = Vec::new();
    let mut requirements = Vec::new();
    let mut selected_profile_labels = Vec::new();
    let mut source_labels = Vec::new();

    for (source, python_deps) in &loaded {
        let profile_names = resolve_profile_names(python_deps, &profile_policy);
        let unavailable = missing_profiles(python_deps, &profile_names);
        if !unavailable.is_empty() {
            let mut available: Vec<_> = python_deps.profiles.keys().cloned().collect();
            available.sort();
            resolution_errors.push(format!(
                "{}: profile(s) not found: {}; available profiles: {}",
                source,
                unavailable.join(", "),
                available.join(", ")
            ));
            continue;
        }

        source_labels.push(source.clone());
        selected_profile_labels.push(selected_profiles_label(source, &profile_names));
        for profile_name in &profile_names {
            if let Some(profile) = python_deps.profiles.get(profile_name) {
                packages.extend(
                    profile
                        .packages
                        .iter()
                        .map(|package| package.trim().to_string())
                        .filter(|package| !package.is_empty()),
                );
                if let Some(profile_requirements) = &profile.requirements {
                    requirements.extend(profile_requirements.iter().cloned());
                }
            }
        }
    }

    if !resolution_errors.is_empty() {
        return Err(format!(
            "Could not resolve workspace Python dependencies:\n- {}",
            resolution_errors.join("\n- ")
        )
        .into());
    }

    packages.sort();
    packages.dedup();
    selected_profile_labels.sort();
    selected_profile_labels.dedup();
    source_labels.sort();
    source_labels.dedup();

    let mut dependency_plan = DependencyPlan::from_packages(packages.iter().cloned());
    let (requirements_files, mut has_editable_local_sources) =
        fingerprint_requirement_graph(workspace_path, &requirements, &mut dependency_plan)?;
    fingerprint_inline_package_sources(
        workspace_path,
        &packages,
        &mut dependency_plan,
        &mut has_editable_local_sources,
    )?;

    Ok(ResolvedWorkspaceDependencies {
        dependency_plan,
        selected_profile_labels,
        source_labels,
        packages,
        requirements_files,
        has_editable_local_sources,
        resolution: WorkspaceDependencyResolution::Files {
            paths: python_deps_files.to_vec(),
            profile_policy,
        },
    })
}

fn fingerprint_inline_package_sources(
    workspace_path: &Path,
    packages: &[String],
    dependency_plan: &mut DependencyPlan,
    has_editable_local_sources: &mut bool,
) -> Result<(), Box<dyn std::error::Error>> {
    for (index, package) in packages.iter().enumerate() {
        let line = index + 1;
        let tokens = tokenize_requirement_line(package)
            .map_err(|error| format!("inline package {}: {}", line, error))?;
        let mut errors = Vec::new();
        let local_sources = parse_local_distribution_references(line, &tokens, &mut errors);
        if !errors.is_empty() {
            return Err(format!(
                "Invalid inline Python package input:\n- {}",
                errors.join("\n- ")
            )
            .into());
        }
        for local_source in local_sources {
            let Some(candidate) =
                resolve_local_distribution_reference(workspace_path, &local_source)
                    .map_err(|error| format!("inline package {}: {}", line, error))?
            else {
                continue;
            };
            let canonical = std::fs::canonicalize(&candidate).map_err(|error| {
                format!(
                    "inline package {} local source is not readable at {}: {}",
                    line,
                    candidate.display(),
                    error
                )
            })?;
            let fingerprint = fingerprint_local_distribution(&canonical)?;
            dependency_plan.push(NormalizedRequirement::package(format!(
                "cim-local-source:{}:{}",
                if local_source.editable {
                    "editable"
                } else {
                    "fixed"
                },
                fingerprint
            )));
            *has_editable_local_sources |= local_source.editable;
        }
    }
    Ok(())
}

fn fingerprint_requirement_graph(
    workspace_path: &Path,
    requirements: &[String],
    dependency_plan: &mut DependencyPlan,
) -> Result<(Vec<PathBuf>, bool), Box<dyn std::error::Error>> {
    let canonical_workspace = std::fs::canonicalize(workspace_path).unwrap_or_else(|_| {
        if workspace_path.is_absolute() {
            workspace_path.to_path_buf()
        } else {
            std::env::current_dir()
                .map(|current| current.join(workspace_path))
                .unwrap_or_else(|_| workspace_path.to_path_buf())
        }
    });
    let mut roots = std::collections::BTreeMap::new();
    let mut errors = Vec::new();

    for requirement in requirements {
        let reference = requirement.trim();
        let candidate = match resolve_requirement_reference(workspace_path, reference, None) {
            Ok(candidate) => candidate,
            Err(error) => {
                errors.push(error);
                continue;
            }
        };
        let label = requirement_path_label(&canonical_workspace, &candidate);
        match std::fs::canonicalize(&candidate) {
            Ok(path) => {
                roots.insert(requirement_path_label(&canonical_workspace, &path), path);
            }
            Err(_) => errors.push(format!(
                "requirements file not found or unreadable: {}",
                label
            )),
        }
    }

    let mut visited = std::collections::HashSet::new();
    let mut has_editable_local_sources = false;
    for requirement in roots.values() {
        fingerprint_requirement_file(
            requirement,
            &canonical_workspace,
            dependency_plan,
            &mut visited,
            &mut errors,
            &mut has_editable_local_sources,
        );
    }

    if !errors.is_empty() {
        errors.sort();
        errors.dedup();
        return Err(format!(
            "Invalid Python requirements input:\n- {}",
            errors.join("\n- ")
        )
        .into());
    }

    Ok((roots.into_values().collect(), has_editable_local_sources))
}

fn fingerprint_requirement_file(
    requirement_path: &Path,
    workspace_path: &Path,
    dependency_plan: &mut DependencyPlan,
    visited: &mut std::collections::HashSet<PathBuf>,
    errors: &mut Vec<String>,
    has_editable_local_sources: &mut bool,
) {
    if !visited.insert(requirement_path.to_path_buf()) {
        return;
    }

    let label = requirement_path_label(workspace_path, requirement_path);
    let content = match std::fs::read(requirement_path) {
        Ok(content) => content,
        Err(_) => {
            errors.push(format!(
                "requirements file not found or unreadable: {}",
                label
            ));
            return;
        }
    };

    dependency_plan.push(NormalizedRequirement::requirements_file(
        &label,
        sha256_hex(&content),
    ));

    let content = match std::str::from_utf8(&content) {
        Ok(content) => content,
        Err(_) => {
            errors.push(format!("requirements file is not valid UTF-8: {}", label));
            return;
        }
    };
    let (references, local_sources, parse_errors) =
        parse_requirement_references(content.strip_prefix('\u{feff}').unwrap_or(content));
    errors.extend(
        parse_errors
            .into_iter()
            .map(|error| format!("{}: {}", label, error)),
    );

    let requirement_base = requirement_path.parent().unwrap_or(Path::new("."));
    for local_source in local_sources {
        let candidate = match resolve_local_distribution_reference(workspace_path, &local_source) {
            Ok(Some(candidate)) => candidate,
            Ok(None) => continue,
            Err(error) => {
                errors.push(format!("{}: {}", label, error));
                continue;
            }
        };
        match fingerprint_local_distribution(&candidate) {
            Ok(fingerprint) => {
                dependency_plan.push(NormalizedRequirement::package(format!(
                    "__cim_local_distribution_sha256__={fingerprint}"
                )));
                *has_editable_local_sources |= local_source.editable;
            }
            Err(error) => errors.push(format!(
                "{}:{}: local distribution not found or unreadable: {} ({})",
                label,
                local_source.line,
                candidate.display(),
                error
            )),
        }
    }

    for reference in references {
        if reference.path.contains("://") {
            continue;
        }
        let candidate = match resolve_requirement_reference(
            requirement_base,
            &reference.path,
            Some(reference.line),
        ) {
            Ok(candidate) => candidate,
            Err(error) => {
                errors.push(format!("{}: {}", label, error));
                continue;
            }
        };
        let referenced_label = requirement_path_label(workspace_path, &candidate);
        let canonical = match std::fs::canonicalize(&candidate) {
            Ok(path) => path,
            Err(_) => {
                errors.push(format!(
                    "{}:{}: referenced requirements file not found or unreadable: {}",
                    label, reference.line, referenced_label
                ));
                continue;
            }
        };
        fingerprint_requirement_file(
            &canonical,
            workspace_path,
            dependency_plan,
            visited,
            errors,
            has_editable_local_sources,
        );
    }
}

fn resolve_requirement_reference(
    base: &Path,
    reference: &str,
    line: Option<usize>,
) -> Result<PathBuf, String> {
    let reference = reference.trim();
    let location = line
        .map(|line| format!(" at line {}", line))
        .unwrap_or_default();
    if reference.is_empty() {
        return Err(format!(
            "local requirement reference{} has an empty path",
            location
        ));
    }
    if reference.contains("${") {
        return Err(format!(
            "unresolved requirement reference{} is not supported",
            location
        ));
    }

    let path = Path::new(reference);
    Ok(if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    })
}

fn requirement_path_label(workspace_path: &Path, requirement_path: &Path) -> String {
    if let Ok(relative) = requirement_path.strip_prefix(workspace_path) {
        return relative.to_string_lossy().replace('\\', "/");
    }

    let identity = sha256_hex(requirement_path.to_string_lossy().as_bytes());
    format!("__external__/{}", identity)
}

fn resolve_local_distribution_reference(
    base: &Path,
    reference: &LocalDistributionReference,
) -> Result<Option<PathBuf>, String> {
    let value = reference.path.trim();
    if value.is_empty() {
        return Err(format!(
            "line {}: local distribution reference has an empty path",
            reference.line
        ));
    }

    let lower = value.to_ascii_lowercase();
    if ["git+file://", "hg+file://", "svn+file://", "bzr+file://"]
        .iter()
        .any(|prefix| lower.starts_with(prefix))
    {
        return Err(format!(
            "line {}: local VCS requirements cannot be safely fingerprinted",
            reference.line
        ));
    }

    if value
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("file://"))
    {
        return file_url_path(&value[7..]).map(Some).map_err(|error| {
            format!(
                "line {}: invalid local distribution URL {} ({})",
                reference.line, value, error
            )
        });
    }
    if has_remote_scheme(value) {
        return Ok(None);
    }

    let raw_path = Path::new(value);
    let explicitly_local = reference.editable
        || reference.direct_reference
        || raw_path.is_absolute()
        || value == "."
        || value == ".."
        || value.starts_with("./")
        || value.starts_with("../")
        || value.contains('/')
        || value.contains('\\')
        || looks_like_distribution_archive(value);
    let path_value = if explicitly_local {
        strip_path_extras(value)
    } else {
        value
    };
    let path = Path::new(path_value);
    let candidate = if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    };

    if explicitly_local || std::fs::symlink_metadata(&candidate).is_ok() {
        Ok(Some(candidate))
    } else {
        Ok(None)
    }
}

fn strip_path_extras(value: &str) -> &str {
    value
        .find('[')
        .filter(|index| value.ends_with(']') && *index > 0)
        .map(|index| &value[..index])
        .unwrap_or(value)
}

fn looks_like_distribution_archive(value: &str) -> bool {
    let value = value.to_ascii_lowercase();
    [
        ".whl", ".zip", ".tar", ".tar.gz", ".tar.bz2", ".tar.xz", ".tgz",
    ]
    .iter()
    .any(|suffix| value.ends_with(suffix))
}

fn has_remote_scheme(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    if let Some(separator) = value.find(':') {
        let scheme = &value[..separator];
        let valid_scheme = !scheme.is_empty()
            && scheme.as_bytes()[0].is_ascii_alphabetic()
            && scheme
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'.'));
        let drive_path =
            separator == 1 && matches!(value.as_bytes().get(2), Some(b'/') | Some(b'\\'));
        if valid_scheme && !drive_path {
            return true;
        }
    }
    ["git+", "hg+", "svn+", "bzr+"]
        .iter()
        .any(|prefix| lower.starts_with(prefix))
}

fn file_url_path(encoded_path: &str) -> Result<PathBuf, String> {
    let encoded_path = encoded_path
        .split(['#', '?'])
        .next()
        .unwrap_or(encoded_path);
    let decoded = percent_decode_file_url(encoded_path)?;
    #[cfg(windows)]
    {
        let local_path = if let Some(path) = decoded.strip_prefix("localhost/") {
            format!("/{}", path)
        } else if decoded.starts_with('/') {
            decoded
        } else {
            return Ok(PathBuf::from(format!("\\\\{}", decoded.replace('/', "\\"))));
        };
        let local_path = if local_path.len() >= 3
            && local_path.starts_with('/')
            && local_path.as_bytes()[2] == b':'
            && local_path.as_bytes()[1].is_ascii_alphabetic()
        {
            local_path[1..].to_string()
        } else {
            local_path
        };
        return Ok(PathBuf::from(local_path));
    }

    #[cfg(not(windows))]
    {
        if decoded.starts_with('/') {
            Ok(PathBuf::from(decoded))
        } else if let Some(path) = decoded.strip_prefix("localhost/") {
            Ok(PathBuf::from(format!("/{}", path)))
        } else {
            Err("file:// URL must identify a local absolute path".to_string())
        }
    }
}

fn percent_decode_file_url(encoded: &str) -> Result<String, String> {
    let input = encoded.as_bytes();
    let mut decoded = Vec::with_capacity(input.len());
    let mut index = 0;
    while index < input.len() {
        if input[index] == b'%' {
            let hex = input
                .get(index + 1..index + 3)
                .ok_or_else(|| "incomplete percent escape".to_string())?;
            let value = (decode_hex_byte(hex[0])? << 4) | decode_hex_byte(hex[1])?;
            decoded.push(value);
            index += 3;
        } else {
            decoded.push(input[index]);
            index += 1;
        }
    }
    String::from_utf8(decoded).map_err(|_| "percent-decoded path is not valid UTF-8".to_string())
}

fn decode_hex_byte(byte: u8) -> Result<u8, String> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        b'A'..=b'F' => Ok(byte - b'A' + 10),
        _ => Err("invalid percent escape".to_string()),
    }
}

fn fingerprint_local_distribution(path: &Path) -> io::Result<String> {
    fingerprint_local_distribution_entry(path, &mut std::collections::HashSet::new())
}

fn fingerprint_local_distribution_entry(
    path: &Path,
    active_directories: &mut std::collections::HashSet<PathBuf>,
) -> io::Result<String> {
    let metadata = std::fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() {
        let target = std::fs::read_link(path)?;
        let resolved_target = std::fs::canonicalize(path)?;
        let target_fingerprint =
            fingerprint_local_distribution_entry(&resolved_target, active_directories)?;
        return Ok(framed_fingerprint(&[
            b"symlink",
            &os_str_bytes(target.as_os_str()),
            target_fingerprint.as_bytes(),
        ]));
    }
    if metadata.is_file() {
        return Ok(framed_fingerprint(&[b"file", &std::fs::read(path)?]));
    }
    if !metadata.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unsupported local distribution file type",
        ));
    }

    let canonical_directory = std::fs::canonicalize(path)?;
    if !active_directories.insert(canonical_directory.clone()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "local distribution directory contains a symlink cycle",
        ));
    }
    let mut entries = std::fs::read_dir(path)?.collect::<Result<Vec<_>, _>>()?;
    entries.sort_by(|left, right| {
        os_str_bytes(&left.file_name()).cmp(&os_str_bytes(&right.file_name()))
    });
    let mut directory = Vec::new();
    directory.extend_from_slice(b"directory");
    for entry in entries {
        if should_ignore_local_distribution_entry(&entry.file_name()) {
            continue;
        }
        let child_fingerprint =
            fingerprint_local_distribution_entry(&entry.path(), active_directories)?;
        append_framed_hash_input(&mut directory, &os_str_bytes(&entry.file_name()));
        append_framed_hash_input(&mut directory, child_fingerprint.as_bytes());
    }
    active_directories.remove(&canonical_directory);
    Ok(sha256_hex(directory))
}

fn should_ignore_local_distribution_entry(name: &std::ffi::OsStr) -> bool {
    let name = name.to_string_lossy().to_ascii_lowercase();
    matches!(
        name.as_str(),
        ".git"
            | ".hg"
            | ".svn"
            | ".tox"
            | ".nox"
            | ".venv"
            | ".mypy_cache"
            | ".pytest_cache"
            | "__pycache__"
            | "build"
            | "dist"
            | ".cim"
    ) || name.contains(".cim-backup-")
        || name.contains(".cim-staging-")
        || name.contains(".cim-link-staging-")
        || name.ends_with(".egg-info")
        || name.ends_with(".dist-info")
        || name.ends_with(".pyc")
        || name.ends_with(".pyo")
}

fn framed_fingerprint(parts: &[&[u8]]) -> String {
    let mut framed = Vec::new();
    for part in parts {
        append_framed_hash_input(&mut framed, part);
    }
    sha256_hex(framed)
}

fn append_framed_hash_input(output: &mut Vec<u8>, input: &[u8]) {
    output.extend_from_slice(&(input.len() as u64).to_le_bytes());
    output.extend_from_slice(input);
}

fn os_str_bytes(value: &std::ffi::OsStr) -> Vec<u8> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        value.as_bytes().to_vec()
    }
    #[cfg(not(unix))]
    {
        value.to_string_lossy().as_bytes().to_vec()
    }
}

#[derive(Debug, PartialEq, Eq)]
struct RequirementReference {
    path: String,
    line: usize,
}

#[derive(Debug, PartialEq, Eq)]
struct LocalDistributionReference {
    path: String,
    line: usize,
    editable: bool,
    direct_reference: bool,
}

fn parse_requirement_references(
    content: &str,
) -> (
    Vec<RequirementReference>,
    Vec<LocalDistributionReference>,
    Vec<String>,
) {
    let mut references = Vec::new();
    let mut local_sources = Vec::new();
    let mut errors = Vec::new();
    // Pip supports continuations, comments, quotes, and compact `-rfile` /
    // `--requirement=file` options. Tokenize first so those forms are handled
    // without ever retaining package-file contents in the resolved plan.
    for (line_number, line) in logical_requirement_lines(content) {
        let tokens = match tokenize_requirement_line(&line) {
            Ok(tokens) => tokens,
            Err(error) => {
                errors.push(format!("line {}: {}", line_number, error));
                continue;
            }
        };
        let mut index = 0;
        while index < tokens.len() {
            let token = &tokens[index];
            let reference = if matches!(
                token.as_str(),
                "-r" | "--requirement" | "-c" | "--constraint"
            ) {
                index += 1;
                match tokens.get(index) {
                    Some(path) => Some(path.clone()),
                    None => {
                        errors.push(format!(
                            "line {}: {} is missing a local file path",
                            line_number, token
                        ));
                        None
                    }
                }
            } else if let Some(path) = token
                .strip_prefix("--requirement=")
                .or_else(|| token.strip_prefix("--constraint="))
            {
                Some(path.to_string())
            } else if (token.starts_with("-r") || token.starts_with("-c")) && token.len() > 2 {
                Some(token[2..].trim_start_matches('=').to_string())
            } else {
                None
            };

            if let Some(path) = reference {
                if path.trim().is_empty() {
                    errors.push(format!(
                        "line {}: requirement reference has an empty path",
                        line_number
                    ));
                } else {
                    references.push(RequirementReference {
                        path,
                        line: line_number,
                    });
                }
            }
            index += 1;
        }
        local_sources.extend(parse_local_distribution_references(
            line_number,
            &tokens,
            &mut errors,
        ));
    }
    (references, local_sources, errors)
}

fn parse_local_distribution_references(
    line_number: usize,
    tokens: &[String],
    errors: &mut Vec<String>,
) -> Vec<LocalDistributionReference> {
    for (index, token) in tokens.iter().enumerate() {
        let find_links_value = if matches!(token.as_str(), "-f" | "--find-links") {
            match tokens.get(index + 1) {
                Some(value) => Some(value.clone()),
                None => {
                    errors.push(format!(
                        "line {}: {} is missing a local file path",
                        line_number, token
                    ));
                    return Vec::new();
                }
            }
        } else if let Some(value) = token
            .strip_prefix("--find-links=")
            .or_else(|| token.strip_prefix("-f="))
        {
            Some(value.to_string())
        } else if token.starts_with("-f") && !token.starts_with("--") && token.len() > 2 {
            Some(token[2..].to_string())
        } else {
            None
        };
        if let Some(path) = find_links_value {
            return vec![LocalDistributionReference {
                path,
                line: line_number,
                editable: false,
                direct_reference: true,
            }];
        }

        let editable_value = if matches!(token.as_str(), "-e" | "--editable") {
            match tokens.get(index + 1) {
                Some(value) => Some(value.clone()),
                None => {
                    errors.push(format!(
                        "line {}: {} is missing a local file path",
                        line_number, token
                    ));
                    return Vec::new();
                }
            }
        } else if let Some(value) = token
            .strip_prefix("--editable=")
            .or_else(|| token.strip_prefix("-e="))
        {
            Some(value.to_string())
        } else if token.starts_with("-e") && !token.starts_with("--") && token.len() > 2 {
            Some(token[2..].to_string())
        } else {
            None
        };

        if let Some(path) = editable_value {
            if path.trim().is_empty() {
                errors.push(format!(
                    "line {}: editable requirement has an empty path",
                    line_number
                ));
                return Vec::new();
            }
            return vec![LocalDistributionReference {
                path,
                line: line_number,
                editable: true,
                direct_reference: false,
            }];
        }
    }

    for (index, token) in tokens.iter().enumerate() {
        if token == "@" {
            return tokens.get(index + 1).map_or_else(Vec::new, |path| {
                vec![LocalDistributionReference {
                    path: path.clone(),
                    line: line_number,
                    editable: false,
                    direct_reference: true,
                }]
            });
        }
        if let Some((name, path)) = token.split_once('@') {
            if !name.is_empty() && !path.is_empty() {
                return vec![LocalDistributionReference {
                    path: path.to_string(),
                    line: line_number,
                    editable: false,
                    direct_reference: true,
                }];
            }
        }
    }

    tokens
        .first()
        .filter(|token| !token.starts_with('-'))
        .map(|path| {
            vec![LocalDistributionReference {
                path: path.clone(),
                line: line_number,
                editable: false,
                direct_reference: false,
            }]
        })
        .unwrap_or_default()
}

fn logical_requirement_lines(content: &str) -> Vec<(usize, String)> {
    let mut logical = Vec::new();
    let mut current = String::new();
    let mut start_line = 1;

    for (index, physical) in content.lines().enumerate() {
        let line_number = index + 1;
        if current.is_empty() {
            start_line = line_number;
        }
        let physical = physical.strip_suffix('\r').unwrap_or(physical);
        let trimmed = physical.trim_end();
        if trimmed.ends_with('\\') {
            current.push_str(trimmed.strip_suffix('\\').unwrap_or(trimmed));
            current.push(' ');
        } else {
            current.push_str(physical);
            logical.push((start_line, std::mem::take(&mut current)));
        }
    }
    if !current.is_empty() {
        logical.push((start_line, current));
    }
    logical
}

fn tokenize_requirement_line(line: &str) -> Result<Vec<String>, String> {
    let mut tokens = Vec::new();
    let mut token = String::new();
    let mut chars = line.chars().peekable();
    let mut quote = None;

    while let Some(character) = chars.next() {
        if let Some(active_quote) = quote {
            if character == active_quote {
                quote = None;
            } else if character == '\\' && active_quote == '"' {
                match chars.next() {
                    Some(escaped) => token.push(escaped),
                    None => return Err("unfinished escape sequence".to_string()),
                }
            } else {
                token.push(character);
            }
            continue;
        }

        match character {
            '\'' | '"' => quote = Some(character),
            '\\' => match chars.next() {
                Some(escaped)
                    if escaped.is_whitespace() || matches!(escaped, '\\' | '\'' | '"' | '#') =>
                {
                    token.push(escaped)
                }
                Some(escaped) => {
                    token.push('\\');
                    token.push(escaped);
                }
                None => return Err("unfinished escape sequence".to_string()),
            },
            '#' if token.is_empty() => break,
            character if character.is_whitespace() => {
                if !token.is_empty() {
                    tokens.push(std::mem::take(&mut token));
                }
            }
            _ => token.push(character),
        }
    }

    if quote.is_some() {
        return Err("unterminated quoted value".to_string());
    }
    if !token.is_empty() {
        tokens.push(token);
    }
    Ok(tokens)
}

fn build_workspace_resolver_args(resolved: &ResolvedWorkspaceDependencies) -> Vec<String> {
    let mut args = resolved.packages.clone();
    for requirement in &resolved.requirements_files {
        args.push("-r".to_string());
        args.push(requirement.to_string_lossy().into_owned());
    }
    args
}

fn announce_resolved_dependencies(resolved: &ResolvedWorkspaceDependencies) {
    for source in &resolved.source_labels {
        messages::verbose(&format!("Loading Python dependencies from {}", source));
    }
    for selection in &resolved.selected_profile_labels {
        messages::verbose(&format!("Using Python profiles: {}", selection));
    }
    messages::verbose(&format!(
        "Resolved Python dependency fingerprint: {}",
        resolved.dependency_plan.fingerprint()
    ));
}

fn install_resolved_workspace_dependencies(
    workspace_path: &Path,
    opts: &PipInstallOptions,
    resolved: &ResolvedWorkspaceDependencies,
) -> Result<(), Box<dyn std::error::Error>> {
    announce_resolved_dependencies(resolved);
    let install_args = build_workspace_resolver_args(resolved);
    let workspace_venv = resolve_venv_dir(workspace_path, opts.direnv_cfg);
    let existing_symlink = std::fs::symlink_metadata(&workspace_venv)
        .map(|metadata| metadata.file_type().is_symlink())
        .unwrap_or(false);
    let use_symlink = if opts.force {
        opts.symlink
    } else {
        opts.symlink || existing_symlink
    };
    messages::status(&format!(
        "Installing {} unique package(s) and {} requirements file(s)",
        resolved.packages.len(),
        resolved.requirements_files.len()
    ));

    if use_symlink {
        resolved.reject_unshareable_symlink()?;
        let (backend, plan) = mirror_environment_plan(
            opts.mirror_path,
            opts.python_version,
            opts.python_backend,
            &resolved.selected_profile_labels,
            resolved.dependency_plan.clone(),
            Some(workspace_path),
        )?;
        let plan = plan.with_profile_override(opts.profile_override.map(str::to_owned));
        update_symlink_environment(
            &workspace_venv,
            &backend,
            &plan,
            &install_args,
            workspace_path,
            opts.cert_validation,
            opts.force,
            || resolved.validate_environment_plan(workspace_path, &plan),
        )?;
    } else {
        let (backend, plan) = build_python_environment_plan(
            PythonEnvironmentScope::Workspace,
            workspace_venv,
            opts.python_version,
            opts.python_backend,
            &resolved.selected_profile_labels,
            resolved.dependency_plan.clone(),
            Some(workspace_path),
        )?;
        let plan = plan.with_profile_override(opts.profile_override.map(str::to_owned));
        update_direct_environment(
            &backend,
            &plan,
            &install_args,
            workspace_path,
            opts.cert_validation,
            opts.force,
            || resolved.validate_environment_plan(workspace_path, &plan),
        )?;
    }
    if install_args.is_empty() {
        messages::info("Selected Python profiles have no packages to install");
    }
    messages::verbose("Successfully installed Python dependencies in virtual environment");
    Ok(())
}

/// Returns the flag that makes the given package manager command
/// non-interactive (skip its own confirmation prompt), if known.
fn non_interactive_flag(command: &str) -> Option<&'static str> {
    match command.split_whitespace().next()? {
        "apt-get" | "apt" | "dnf" | "yum" | "zypper" => Some("-y"),
        "pacman" => Some("--noconfirm"),
        _ => None,
    }
}

/// Install prerequisites based on OS dependencies configuration
/// Install OS dependencies from every `os-dependencies.yml`-family file
/// found in the workspace: the primary target's own file, plus one for
/// every `extends:` ancestor that contributed one (`<target>-os-dependencies.yml`,
/// copied in verbatim by `cim init`; see `workspace::discover_dependency_files`).
///
/// These files are not merged/overlay-able -- each is installed from in
/// full, independently. Running the underlying package manager command more
/// than once (e.g. `brew install`/`apt install` for both the primary and an
/// inherited file) is expected and harmless.
///
/// Returns `true` if at least one file was found and processed.
pub(crate) fn install_os_deps_from_workspace(
    workspace_path: &Path,
    skip_prompt: bool,
    no_sudo: bool,
) -> bool {
    let files = dsdk_cli::workspace::discover_dependency_files(workspace_path, OS_DEPS_FILE);
    if files.is_empty() {
        return false;
    }

    for path in &files {
        messages::status(&format!(
            "Installing OS dependencies from {}",
            path.display()
        ));
        match config::load_os_dependencies(path) {
            Ok(os_deps) => install_prerequisites(&os_deps, skip_prompt, no_sudo),
            Err(e) => messages::error(&format!("Failed to load {}: {}", path.display(), e)),
        }
    }
    true
}

/// Install Python packages from every `python-dependencies.yml`-family file
/// found in the workspace, mirroring `install_os_deps_from_workspace`
/// above: the primary target's own file plus one per `extends:` ancestor
/// that contributed one. Each file's own `default:` profile is used unless
/// `profile_override` is given, in which case every selected profile must
/// exist in every file.
///
/// Returns `true` if at least one file was found and processed. All files,
/// profile selections, and requirements-file references are validated before
/// the workspace venv is created or changed.
pub(crate) fn install_pip_from_workspace(
    workspace_path: &Path,
    opts: &PipInstallOptions,
) -> Result<bool, Box<dyn std::error::Error>> {
    let files = dsdk_cli::workspace::discover_dependency_files(workspace_path, PYTHON_DEPS_FILE);
    if files.is_empty() {
        return Ok(false);
    }

    if files.len() == 1 {
        install_python_packages_from_file(&files[0], workspace_path, opts)?;
        return Ok(true);
    }

    let resolved = resolve_workspace_dependencies(workspace_path, &files, opts.profile_override)?;
    install_resolved_workspace_dependencies(workspace_path, opts, &resolved)?;
    Ok(true)
}

/// Handle `cim install pip --repair` against the same resolved shared
/// environment used by a normal symlinked install.
fn handle_pip_repair(
    workspace_path: &Path,
    mirror_path: &Path,
    direnv_cfg: Option<&config::DirenvConfig>,
    python_version: Option<&str>,
    python_backend: config::PythonBackend,
    cert_validation: Option<&str>,
) -> Result<(), Box<dyn std::error::Error>> {
    let workspace_link = resolve_venv_dir(workspace_path, direnv_cfg);

    let link_metadata = std::fs::symlink_metadata(&workspace_link).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            format!(
                "No shared virtual environment is linked at {}. Run `cim install pip --symlink` first.",
                workspace_link.display()
            )
        } else {
            format!(
                "Failed to inspect shared virtual environment link {}: {}",
                workspace_link.display(),
                error
            )
        }
    })?;
    if !link_metadata.file_type().is_symlink() {
        return Err(format!(
            "{} is not a shared virtual environment symlink. Run \
             `cim install pip --symlink` first.",
            workspace_link.display()
        )
        .into());
    }
    let existing_target = resolved_symlink_target(&workspace_link)?;
    if !existing_target.exists() {
        return Err(format!(
            "No shared virtual environment found at {} -- nothing to repair. Run \
             `cim install pip --symlink` first.",
            existing_target.display()
        )
        .into());
    }
    let saved_state = read_environment_state(&existing_target)?;
    let marker_profile =
        dsdk_cli::workspace::workspace_marker_python_profile_override(workspace_path)?;
    let profile_override = match marker_profile {
        Some(profile) if profile.is_empty() => None,
        Some(profile) => Some(profile),
        None => saved_state
            .as_ref()
            .and_then(|state| state.profile_override())
            .map(str::to_string),
    };

    let dependency_files =
        dsdk_cli::workspace::discover_dependency_files(workspace_path, PYTHON_DEPS_FILE);
    let resolved = if dependency_files.is_empty() {
        ResolvedWorkspaceDependencies::empty()
    } else {
        resolve_workspace_dependencies(
            workspace_path,
            &dependency_files,
            profile_override.as_deref(),
        )?
    };
    resolved.reject_unshareable_symlink()?;
    let install_args = build_workspace_resolver_args(&resolved);
    let (backend, plan) = mirror_environment_plan(
        mirror_path,
        python_version,
        python_backend,
        &resolved.selected_profile_labels,
        resolved.dependency_plan.clone(),
        Some(workspace_path),
    )?;
    let plan = plan.with_profile_override(profile_override);
    let mirror_venv_path = plan.environment_path();

    if existing_target != mirror_venv_path {
        return Err(format!(
            "{} points at {}, but the current manifest requires {}. Run \
             `cim install pip --symlink --force` to switch it explicitly.",
            workspace_link.display(),
            existing_target.display(),
            mirror_venv_path.display()
        )
        .into());
    }

    match inspect_existing_environment(&plan, true)? {
        ExistingEnvironmentDisposition::Matching => {
            messages::success(&format!(
                "Shared virtual environment at {} is already healthy.",
                mirror_venv_path.display()
            ));
            return Ok(());
        }
        ExistingEnvironmentDisposition::LegacyCompatible => {
            update_symlink_environment(
                &workspace_link,
                &backend,
                &plan,
                &install_args,
                workspace_path,
                cert_validation,
                false,
                || resolved.validate_environment_plan(workspace_path, &plan),
            )?;
            messages::success(&format!(
                "Reconciled Python dependencies for shared virtual environment at {}.",
                mirror_venv_path.display()
            ));
            return Ok(());
        }
        ExistingEnvironmentDisposition::MissingOrBroken => {}
    }

    let state_matches_plan = saved_state
        .as_ref()
        .is_some_and(|state| plan.matches_state(state));
    if state_matches_plan
        && !mirror_venv_path
            .join(PYTHON_ENVIRONMENT_INVALID_FILE)
            .exists()
        && try_in_place_pip_repair_with_plan(mirror_venv_path, &backend, &plan)
    {
        return Ok(());
    }

    messages::info(
        "In-place repair could not restore the interpreter; rebuilding the shared virtual \
         environment with the resolved dependency plan...",
    );
    update_symlink_environment(
        &workspace_link,
        &backend,
        &plan,
        &install_args,
        workspace_path,
        cert_validation,
        true,
        || resolved.validate_environment_plan(workspace_path, &plan),
    )?;
    messages::success(&format!(
        "Shared virtual environment at {} rebuilt from scratch.",
        mirror_venv_path.display()
    ));
    Ok(())
}

fn resolved_symlink_target(link: &Path) -> io::Result<PathBuf> {
    let target = std::fs::read_link(link)?;
    if target.is_absolute() {
        Ok(target)
    } else {
        Ok(link.parent().unwrap_or_else(|| Path::new(".")).join(target))
    }
}

fn try_in_place_pip_repair_with_plan(
    mirror_venv_path: &Path,
    backend: &ResolvedPythonBackend,
    plan: &PythonEnvironmentPlan,
) -> bool {
    let result = (|| -> Result<bool, Box<dyn std::error::Error>> {
        let _lock = crate::venv_lock::MirrorLock::acquire(mirror_venv_path)?;
        let selected_python = backend.interpreter();
        let python_exe = get_venv_python_path(mirror_venv_path);
        if python_exe.symlink_metadata().is_ok() {
            std::fs::remove_file(&python_exe)?;
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(selected_python, &python_exe)?;
        #[cfg(windows)]
        std::fs::copy(selected_python, &python_exe)?;

        if let Some(parent) = selected_python.parent() {
            rewrite_pyvenv_cfg_home(mirror_venv_path, parent);
        }
        let ensurepip = std::process::Command::new(&python_exe)
            .args(["-m", "ensurepip", "--upgrade"])
            .output()?;
        if !ensurepip.status.success() {
            return Ok(false);
        }
        verify_planned_environment(mirror_venv_path, plan)?;
        write_environment_state(mirror_venv_path, plan)?;
        Ok(true)
    })();

    match result {
        Ok(true) => {
            messages::success(&format!(
                "Repaired shared virtual environment at {} in place; no packages were touched.",
                mirror_venv_path.display()
            ));
            true
        }
        Ok(false) => {
            messages::info(
                "In-place repair could not fix the interpreter; rebuilding the virtual environment from scratch...",
            );
            false
        }
        Err(e) => {
            messages::info(&format!(
                "In-place repair attempt failed ({}); rebuilding the virtual environment from scratch...",
                e
            ));
            false
        }
    }
}

pub(crate) fn install_prerequisites(
    os_deps: &config::OsDependencies,
    skip_prompt: bool,
    no_sudo: bool,
) {
    let (os_key, distro_name, detected_version) = detect_os_and_distro();

    let Some(os_config) = resolve_os_config(os_deps, &os_key) else {
        report_missing_os_config(os_deps, &os_key);
        return;
    };

    let Some((distro_config, found_legacy_format)) =
        resolve_distro_config(os_config, &distro_name, &detected_version)
    else {
        report_missing_distro_config(os_config, &os_key, &distro_name, &detected_version);
        return;
    };

    if found_legacy_format {
        messages::info(&format!(
            "Old os-dependencies.yml format detected for '{}'. Consider migrating to '{}-{}' format.",
            distro_name, distro_name, detected_version
        ));
    }

    // Linux package managers (apt-get, dnf, yum, etc.) typically need sudo;
    // macOS brew should NOT use sudo.
    let needs_sudo = !no_sudo && os_key.starts_with("linux");

    let mut packages = distro_config.package_manager.resolved_packages();
    packages.sort();
    announce_install_plan(
        &os_key,
        &distro_name,
        &detected_version,
        distro_config,
        &packages,
        needs_sudo,
    );

    if !confirm_os_deps_install(skip_prompt) {
        return;
    }

    // Determine the package manager's non-interactive flag, if any, so
    // `--yes` also suppresses the package manager's own prompt.
    let non_interactive_flag = if skip_prompt {
        non_interactive_flag(&distro_config.package_manager.command)
    } else {
        None
    };

    let Some((program, all_args)) =
        build_install_command(distro_config, needs_sudo, non_interactive_flag, &packages)
    else {
        messages::error("No installation command found");
        return;
    };

    messages::status(&format!("\nRunning: {} {}", program, all_args.join(" ")));
    run_os_deps_install_command(&program, &all_args, needs_sudo);
}

/// Look up the OS's config entry, falling back from an arch-specific key
/// (e.g. "linux-aarch64") to the generic "linux" one.
fn resolve_os_config<'a>(
    os_deps: &'a config::OsDependencies,
    os_key: &str,
) -> Option<&'a config::OsConfig> {
    os_deps.os_configs.get(os_key).or_else(|| {
        if os_key.starts_with("linux-") {
            os_deps.os_configs.get("linux")
        } else {
            None
        }
    })
}

fn report_missing_os_config(os_deps: &config::OsDependencies, os_key: &str) {
    messages::error(&format!("No configuration found for OS: {}", os_key));
    let available_os: Vec<String> = os_deps.os_configs.keys().cloned().collect();
    messages::status(&format!(
        "Available OS configurations: {}",
        available_os.join(", ")
    ));
}

/// Look up the distro's config entry. Priority: 1) exact match with version
/// (distro-version), 2) bare distro name (legacy). Returns whether the
/// legacy (bare-name) format was the one that matched.
// TODO: Remove backward compatibility for the bare-name format after migration period.
fn resolve_distro_config<'a>(
    os_config: &'a config::OsConfig,
    distro_name: &str,
    detected_version: &str,
) -> Option<(&'a config::DistroConfig, bool)> {
    let distro_key_with_version = format!("{}-{}", distro_name, detected_version);
    if let Some(config) = os_config.distros.get(&distro_key_with_version) {
        return Some((config, false));
    }
    os_config
        .distros
        .get(distro_name)
        .map(|config| (config, true))
}

fn report_missing_distro_config(
    os_config: &config::OsConfig,
    os_key: &str,
    distro_name: &str,
    detected_version: &str,
) {
    messages::error(&format!(
        "No configuration found for distribution: {} (version {})",
        distro_name, detected_version
    ));

    let mut available_distros: Vec<String> = os_config.distros.keys().cloned().collect();
    available_distros.sort();
    messages::status(&format!(
        "Available distributions for {}: {}",
        os_key,
        available_distros.join(", ")
    ));

    messages::info(&format!(
        "Hint: Add '{}-{}' to your os-dependencies.yml to support this OS version.",
        distro_name, detected_version
    ));
}

fn announce_install_plan(
    os_key: &str,
    distro_name: &str,
    detected_version: &str,
    distro_config: &config::DistroConfig,
    packages: &[String],
    needs_sudo: bool,
) {
    messages::status(&format!(
        "Installing packages for {}, {} {} using {}",
        os_key, distro_name, detected_version, distro_config.package_manager.command
    ));

    messages::status("\nPackages to be installed:");
    for package in packages {
        messages::status(&format!("  - {}", package));
    }

    if needs_sudo {
        messages::status(&format!(
            "\n{} This command requires sudo privileges to install system packages.",
            messages::INFO
        ));
        messages::status("  You may be prompted for your password.");
    }
}

/// Prompt for confirmation unless `skip_prompt` (`--yes`) was given. Returns
/// whether the installation should proceed.
fn confirm_os_deps_install(skip_prompt: bool) -> bool {
    if skip_prompt {
        messages::status("\nProceeding with installation (--yes flag specified)...");
        return true;
    }

    messages::status("\nDo you want to proceed with the installation of the above packages on");
    print!("your HOST OS? [y/N]: ");
    use std::io::Write;
    io::stdout().flush().unwrap();

    let mut input = String::new();
    match io::stdin().read_line(&mut input) {
        Ok(_) => {
            let input = input.trim().to_lowercase();
            if input != "y" && input != "yes" {
                messages::status("Installation cancelled.");
                return false;
            }
            true
        }
        Err(e) => {
            messages::error(&format!("Failed to read input: {}", e));
            false
        }
    }
}

/// Build the package manager invocation, prefixing it with `sudo` if needed
/// and appending the non-interactive flag (if any) and the package list.
/// Returns `None` if the configured command is empty.
fn build_install_command(
    distro_config: &config::DistroConfig,
    needs_sudo: bool,
    non_interactive_flag: Option<&'static str>,
    packages: &[String],
) -> Option<(String, Vec<String>)> {
    let mut cmd_parts: Vec<String> = Vec::new();

    let (program, initial_args): (&str, Vec<String>) = if needs_sudo {
        cmd_parts.push("sudo".to_string());
        cmd_parts.extend(
            distro_config
                .package_manager
                .command
                .split_whitespace()
                .map(String::from),
        );
        ("sudo", cmd_parts[1..].to_vec())
    } else {
        cmd_parts.extend(
            distro_config
                .package_manager
                .command
                .split_whitespace()
                .map(String::from),
        );
        (cmd_parts[0].as_str(), cmd_parts[1..].to_vec())
    };

    let mut all_args = initial_args;
    if let Some(flag) = non_interactive_flag {
        all_args.push(flag.to_string());
    }
    all_args.extend(packages.iter().cloned());

    if cmd_parts.is_empty() {
        return None;
    }

    Some((program.to_string(), all_args))
}

fn run_os_deps_install_command(program: &str, all_args: &[String], needs_sudo: bool) {
    match std::process::Command::new(program).args(all_args).status() {
        Ok(status) if status.success() => {
            messages::success("Successfully installed OS dependencies");
        }
        Ok(status) => {
            messages::error(&format!("Installation failed with exit code: {}", status));
            if needs_sudo && status.code() == Some(1) {
                messages::info(
                    "Hint: If you see 'permission denied' errors, ensure you have sudo privileges.",
                );
                messages::info("      You can skip sudo with --no-sudo if running as root or with special apt configuration.");
            }
        }
        Err(e) => {
            messages::error(&format!("Failed to execute installation command: {}", e));
            if needs_sudo {
                messages::info(
                    "Hint: Make sure 'sudo' is installed and you have permission to use it.",
                );
            }
        }
    }
}

/// Detect the current operating system, distribution, and version
/// Returns (os_key, distro, version) where:
/// - os_key: OS name with architecture (e.g., "linux-aarch64", "macos")
/// - distro: Distribution name (e.g., "ubuntu", "fedora", "macos")
/// - version: Version string (e.g., "24.04", "42", "any")
pub(crate) fn detect_os_and_distro() -> (String, String, String) {
    #[cfg(target_os = "linux")]
    {
        let mut distro = String::from("unknown");
        let mut version = String::from("unknown");

        // Try to read /etc/os-release to detect Linux distribution and version
        if let Ok(contents) = std::fs::read_to_string("/etc/os-release") {
            for line in contents.lines() {
                if line.starts_with("ID=") {
                    distro = line
                        .strip_prefix("ID=")
                        .unwrap_or("unknown")
                        .trim_matches('"')
                        .to_string();
                } else if line.starts_with("VERSION_ID=") {
                    version = line
                        .strip_prefix("VERSION_ID=")
                        .unwrap_or("unknown")
                        .trim_matches('"')
                        .to_string();
                }
            }
        }

        // Build architecture-aware OS key (e.g., "linux-aarch64", "linux-x86_64")
        let os_key = format!("linux-{}", std::env::consts::ARCH);
        (os_key, distro, version)
    }

    #[cfg(target_os = "macos")]
    {
        ("macos".to_string(), "macos".to_string(), "any".to_string())
    }

    #[cfg(target_os = "windows")]
    {
        (
            "windows".to_string(),
            "windows".to_string(),
            "any".to_string(),
        )
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        (
            "unknown".to_string(),
            "unknown".to_string(),
            "unknown".to_string(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn test_non_interactive_flag() {
        assert_eq!(non_interactive_flag("apt-get install"), Some("-y"));
        assert_eq!(non_interactive_flag("apt install"), Some("-y"));
        assert_eq!(non_interactive_flag("dnf install"), Some("-y"));
        assert_eq!(non_interactive_flag("yum install"), Some("-y"));
        assert_eq!(non_interactive_flag("zypper install"), Some("-y"));
        assert_eq!(non_interactive_flag("pacman -S"), Some("--noconfirm"));
        assert_eq!(non_interactive_flag("brew install"), None);
        assert_eq!(non_interactive_flag(""), None);
    }

    #[test]
    fn test_python_version_matches_minor_and_patch_requests() {
        assert!(python_version_matches("3.13.7", "3.13").unwrap());
        assert!(python_version_matches("3.13.7", "3.13.7").unwrap());
        assert!(!python_version_matches("3.13.8", "3.13.7").unwrap());
        assert!(!python_version_matches("3.14.0", "3.13").unwrap());
        assert!(!python_version_matches("3.13.7rc1", "3.13.7").unwrap());
        assert!(!python_version_matches("3.13.7a2", "3.13").unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn test_explicit_backends_never_fall_back() {
        use std::os::unix::fs::PermissionsExt;

        let (_temp_dir, workspace_path) = create_test_workspace();
        let python = write_fake_runtime(&workspace_path, "python3.13", "3.13.7");
        let uv = workspace_path.join("uv");
        let uv_marker = workspace_path.join("uv-ran");
        fs::write(
            &uv,
            format!("#!/bin/sh\n: > '{}'\nexit 0\n", uv_marker.display()),
        )
        .unwrap();
        fs::set_permissions(&uv, fs::Permissions::from_mode(0o755)).unwrap();

        let pip = ResolvedPythonBackend::resolve_with(
            config::PythonBackend::Pip,
            Some("3.13"),
            None,
            Some(&uv),
            Some(&python),
        )
        .unwrap();
        assert!(matches!(pip, ResolvedPythonBackend::Pip { .. }));
        assert!(
            !uv_marker.exists(),
            "explicit pip policy must not invoke an available uv"
        );

        let error = ResolvedPythonBackend::resolve_with(
            config::PythonBackend::Uv,
            None,
            None,
            None,
            Some(&python),
        )
        .unwrap_err();
        assert!(error.to_string().contains("backend 'uv' is required"));
    }

    #[cfg(unix)]
    #[test]
    fn test_auto_preserves_uv_then_pip_selection_order() {
        use std::os::unix::fs::PermissionsExt;

        let (_temp_dir, workspace_path) = create_test_workspace();
        let python = write_fake_runtime(&workspace_path, "python3", "3.13.7");
        let uv = workspace_path.join("uv");
        fs::write(&uv, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&uv, fs::Permissions::from_mode(0o755)).unwrap();

        let with_uv = ResolvedPythonBackend::resolve_with(
            config::PythonBackend::Auto,
            None,
            None,
            Some(&uv),
            Some(&python),
        )
        .unwrap();
        let without_uv = ResolvedPythonBackend::resolve_with(
            config::PythonBackend::Auto,
            None,
            None,
            None,
            Some(&python),
        )
        .unwrap();

        assert!(matches!(with_uv, ResolvedPythonBackend::Uv { .. }));
        assert!(matches!(without_uv, ResolvedPythonBackend::Pip { .. }));
    }

    #[cfg(unix)]
    #[test]
    fn test_uv_provisions_and_verifies_pinned_interpreter() {
        use std::os::unix::fs::PermissionsExt;

        let (_temp_dir, workspace_path) = create_test_workspace();
        let python = write_fake_runtime(&workspace_path, "managed-python", "3.13.7");
        let marker = workspace_path.join("provisioned");
        let uv = workspace_path.join("uv");
        fs::write(
            &uv,
            format!(
                r#"#!/bin/sh
case "$*" in
  *"find --no-project --no-config --system"*) exit 1 ;;
  *"find --no-project --no-config --managed-python"*)
    test -e "{marker}" || exit 1
    echo "{python}"
    ;;
  *"install --no-config 3.13"*)
    : > "{marker}"
    ;;
  *) exit 1 ;;
esac
"#,
                marker = marker.display(),
                python = python.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&uv, fs::Permissions::from_mode(0o755)).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));

        let resolved = ResolvedPythonBackend::resolve_with(
            config::PythonBackend::Uv,
            Some("3.13"),
            None,
            Some(&uv),
            None,
        )
        .unwrap();

        assert!(marker.exists());
        assert_eq!(resolved.interpreter(), python);
    }

    #[cfg(unix)]
    #[test]
    fn test_uv_rejects_resolved_version_that_does_not_match_pin() {
        use std::os::unix::fs::PermissionsExt;

        let (_temp_dir, workspace_path) = create_test_workspace();
        let python = write_fake_runtime(&workspace_path, "managed-python", "3.12.9");
        let uv = workspace_path.join("uv");
        fs::write(&uv, format!("#!/bin/sh\necho '{}'\n", python.display())).unwrap();
        fs::set_permissions(&uv, fs::Permissions::from_mode(0o755)).unwrap();

        let error = ResolvedPythonBackend::resolve_with(
            config::PythonBackend::Uv,
            Some("3.13"),
            None,
            Some(&uv),
            None,
        )
        .unwrap_err();

        assert!(error.to_string().contains("actual version is 3.12.9"));
    }

    fn test_environment_plan(
        environment_path: &Path,
        version: Option<&str>,
        dependencies: DependencyPlan,
    ) -> PythonEnvironmentPlan {
        test_environment_plan_with_profiles(
            environment_path,
            version,
            dependencies,
            &["docs".to_string()],
        )
    }

    fn test_environment_plan_with_profiles(
        environment_path: &Path,
        version: Option<&str>,
        dependencies: DependencyPlan,
        selected_profiles: &[String],
    ) -> PythonEnvironmentPlan {
        test_environment_plan_for_scope(
            PythonEnvironmentScope::Mirror,
            environment_path,
            version,
            dependencies,
            selected_profiles,
        )
    }

    fn test_environment_plan_for_scope(
        scope: PythonEnvironmentScope,
        environment_path: &Path,
        version: Option<&str>,
        dependencies: DependencyPlan,
        selected_profiles: &[String],
    ) -> PythonEnvironmentPlan {
        let runtime = ResolvedPythonRuntime::from_effective_backend(
            EffectivePythonBackend::Pip,
            "3.13.7",
            "cpython-313",
            "linux",
            "x86_64",
            "/fake/python3",
        );
        PythonEnvironmentRequest::new(
            scope,
            environment_path,
            version.map(str::to_owned),
            config::PythonBackend::Pip,
            runtime,
            selected_profiles.iter().cloned(),
            dependencies,
        )
        .plan()
    }

    #[test]
    fn test_pinned_mirror_path_uses_complete_plan_identity() {
        let mirror = PathBuf::from("mirror");
        let first = test_environment_plan(
            &mirror,
            Some("3.13"),
            DependencyPlan::from_packages(["alpha"]),
        );
        let changed = test_environment_plan(
            &mirror,
            Some("3.13"),
            DependencyPlan::from_packages(["beta"]),
        );
        let unpinned =
            test_environment_plan(&mirror, None, DependencyPlan::from_packages(["alpha"]));

        assert_ne!(
            mirror_venv_dir_for_plan(&mirror, &first),
            mirror_venv_dir_for_plan(&mirror, &changed)
        );
        assert_eq!(
            mirror_venv_dir_for_plan(&mirror, &unpinned),
            mirror.join(".venv")
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_missing_state_is_legacy_compatible_only_for_matching_runtime() {
        let (_temp_dir, workspace_path) = create_test_workspace();
        let environment_path = workspace_path.join(".venv");
        let python = get_venv_python_path(&environment_path);
        fs::create_dir_all(python.parent().unwrap()).unwrap();
        fs::copy(
            write_fake_runtime(&workspace_path, "fake-python", "3.13.7"),
            &python,
        )
        .unwrap();
        let plan = test_environment_plan(
            &environment_path,
            Some("3.13"),
            DependencyPlan::from_packages(["alpha"]),
        );

        assert_eq!(
            inspect_existing_environment(&plan, false).unwrap(),
            ExistingEnvironmentDisposition::LegacyCompatible
        );

        fs::copy(
            write_fake_runtime(&workspace_path, "other-python", "3.13.8"),
            &python,
        )
        .unwrap();
        let error = inspect_existing_environment(&plan, false).unwrap_err();
        assert!(error.to_string().contains("Use --force"));
    }

    #[cfg(unix)]
    #[test]
    fn test_state_identity_mismatch_requires_force() {
        let (_temp_dir, workspace_path) = create_test_workspace();
        let environment_path = workspace_path.join(".venv");
        let python = get_venv_python_path(&environment_path);
        fs::create_dir_all(python.parent().unwrap()).unwrap();
        fs::copy(
            write_fake_runtime(&workspace_path, "fake-python", "3.13.7"),
            &python,
        )
        .unwrap();
        let previous = test_environment_plan(
            &environment_path,
            Some("3.13"),
            DependencyPlan::from_packages(["alpha"]),
        );
        let current = test_environment_plan(
            &environment_path,
            Some("3.13"),
            DependencyPlan::from_packages(["beta"]),
        );
        write_environment_state(&environment_path, &previous).unwrap();

        let error = inspect_existing_environment(&current, false).unwrap_err();
        assert!(error
            .to_string()
            .contains("different Python environment identity"));
        assert_eq!(
            inspect_existing_environment(&current, true).unwrap(),
            ExistingEnvironmentDisposition::MissingOrBroken
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_unpinned_shared_environment_preserves_additive_legacy_state() {
        use std::os::unix::fs::PermissionsExt;

        let (_temp_dir, workspace_path) = create_test_workspace();
        let environment_path = workspace_path.join(".venv");
        let python = get_venv_python_path(&environment_path);
        fs::create_dir_all(python.parent().unwrap()).unwrap();
        fs::write(
            &python,
            r#"#!/bin/sh
echo "cim-python-version=3.13.7"
echo "cim-python-implementation=cpython-313"
echo "cim-python-os=linux"
echo "cim-python-architecture=x86_64"
"#,
        )
        .unwrap();
        fs::set_permissions(&python, fs::Permissions::from_mode(0o755)).unwrap();

        let previous = test_environment_plan(
            &environment_path,
            None,
            DependencyPlan::from_packages(["a"]),
        );
        write_environment_state(&environment_path, &previous).unwrap();
        let current = test_environment_plan(
            &environment_path,
            None,
            DependencyPlan::from_packages(["b"]),
        );

        assert_eq!(
            inspect_existing_environment(&current, false).unwrap(),
            ExistingEnvironmentDisposition::LegacyCompatible
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_matching_environment_state_still_installs_requested_packages() {
        use std::os::unix::fs::PermissionsExt;

        let (_temp_dir, workspace_path) = create_test_workspace();
        let environment_path = workspace_path.join(".venv");
        let venv_python = get_venv_python_path(&environment_path);
        fs::create_dir_all(venv_python.parent().unwrap()).unwrap();
        let install_marker = workspace_path.join("pip-install-ran");
        fs::write(
            &venv_python,
            format!(
                r#"#!/bin/sh
case "$*" in
  *cim-python-version*)
    echo "cim-python-version=3.13.7"
    echo "cim-python-implementation=cpython-313"
    echo "cim-python-os=linux"
    echo "cim-python-architecture=x86_64"
    ;;
  *"-m pip install"*)
    printf '%s\n' "$*" > "{marker}"
    ;;
esac
exit 0
"#,
                marker = install_marker.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&venv_python, fs::Permissions::from_mode(0o755)).unwrap();

        let plan = test_environment_plan(
            &environment_path,
            Some("3.13"),
            DependencyPlan::from_packages(["alpha"]),
        );
        write_environment_state(&environment_path, &plan).unwrap();
        let backend = ResolvedPythonBackend::Pip {
            python: PathBuf::from("/unused/python"),
        };

        update_direct_environment(
            &backend,
            &plan,
            &["alpha".to_string()],
            &workspace_path,
            None,
            false,
            || Ok(()),
        )
        .unwrap();

        assert_eq!(
            fs::read_to_string(install_marker).unwrap().trim(),
            "-m pip install --trusted-host pypi.org --trusted-host pypi.python.org --trusted-host files.pythonhosted.org alpha"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_staged_environment_is_not_published_after_dependency_mutation() {
        let (_temp_dir, workspace_path) = create_test_workspace();
        let dependency_file = write_test_file(
            &workspace_path,
            PYTHON_DEPS_FILE,
            r#"profiles:
  docs:
    requirements: [requirements.txt]
default: docs
"#,
        );
        let requirements_file =
            write_test_file(&workspace_path, "requirements.txt", "alpha==1.0\n");
        let replacement =
            write_test_file(&workspace_path, "requirements.changed.txt", "alpha==2.0\n");
        let resolved = resolve_workspace_dependencies(
            &workspace_path,
            std::slice::from_ref(&dependency_file),
            None,
        )
        .unwrap();
        let environment_path = workspace_path.join(".venv");
        fs::create_dir_all(&environment_path).unwrap();
        fs::write(environment_path.join("old"), "preserve me").unwrap();
        let plan = test_environment_plan_for_scope(
            PythonEnvironmentScope::Workspace,
            &environment_path,
            None,
            resolved.dependency_plan.clone(),
            &resolved.selected_profile_labels,
        );
        let installer = write_mutating_installer(
            &workspace_path,
            "mutating-python",
            &requirements_file.display().to_string(),
            &requirements_file,
            &replacement,
        );
        let backend = ResolvedPythonBackend::Pip { python: installer };

        let error = update_direct_environment(
            &backend,
            &plan,
            &build_workspace_resolver_args(&resolved),
            &workspace_path,
            None,
            true,
            || resolved.validate_environment_plan(&workspace_path, &plan),
        )
        .unwrap_err();

        assert!(error.to_string().contains("dependency fingerprint changed"));
        assert_eq!(
            fs::read_to_string(environment_path.join("old")).unwrap(),
            "preserve me"
        );
        assert!(!environment_state_path(&environment_path).exists());
        assert_eq!(
            fs::read_to_string(&requirements_file).unwrap(),
            "alpha==2.0\n"
        );
        assert!(!fs::read_dir(&workspace_path).unwrap().any(|entry| {
            entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .contains("cim-staging")
        }));
    }

    #[cfg(unix)]
    #[test]
    fn test_matching_environment_state_is_invalidated_after_profile_mutation() {
        let (_temp_dir, workspace_path) = create_test_workspace();
        let dependency_file = write_test_file(
            &workspace_path,
            PYTHON_DEPS_FILE,
            r#"profiles:
  docs:
    packages: [alpha]
  dev:
    packages: [alpha]
default: docs
"#,
        );
        let replacement = write_test_file(
            &workspace_path,
            "python-dependencies.changed.yml",
            r#"profiles:
  docs:
    packages: [alpha]
  dev:
    packages: [alpha]
default: dev
"#,
        );
        let resolved = resolve_workspace_dependencies(
            &workspace_path,
            std::slice::from_ref(&dependency_file),
            None,
        )
        .unwrap();
        let environment_path = workspace_path.join(".venv");
        let plan = test_environment_plan_for_scope(
            PythonEnvironmentScope::Workspace,
            &environment_path,
            None,
            resolved.dependency_plan.clone(),
            &resolved.selected_profile_labels,
        );
        let installer = write_mutating_installer(
            &workspace_path,
            "mutating-python",
            "alpha",
            &dependency_file,
            &replacement,
        );
        let venv_python = get_venv_python_path(&environment_path);
        fs::create_dir_all(venv_python.parent().unwrap()).unwrap();
        fs::copy(&installer, &venv_python).unwrap();
        write_environment_state(&environment_path, &plan).unwrap();
        let backend = ResolvedPythonBackend::Pip { python: installer };

        let error = update_direct_environment(
            &backend,
            &plan,
            &build_workspace_resolver_args(&resolved),
            &workspace_path,
            None,
            false,
            || resolved.validate_environment_plan(&workspace_path, &plan),
        )
        .unwrap_err();

        assert!(error.to_string().contains("dependency profiles changed"));
        assert!(error.to_string().contains("state was removed"));
        assert!(!environment_state_path(&environment_path).exists());
        assert!(environment_path
            .join(PYTHON_ENVIRONMENT_INVALID_FILE)
            .exists());
        assert_eq!(
            inspect_existing_environment(&plan, false).unwrap(),
            ExistingEnvironmentDisposition::MissingOrBroken
        );
        assert!(venv_python.exists());
        assert!(fs::read_to_string(&dependency_file)
            .unwrap()
            .contains("default: dev"));
    }

    #[cfg(unix)]
    #[test]
    fn test_publication_restores_previous_environment_on_switch_failure() {
        let (_temp_dir, workspace_path) = create_test_workspace();
        let target = workspace_path.join(".venv");
        let staged = workspace_path.join(".venv-staged");
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("old"), "old").unwrap();
        fs::create_dir_all(&staged).unwrap();
        fs::write(staged.join("new"), "new").unwrap();
        let mut rename_count = 0;

        let error = PublishedPath::publish_with(&staged, &target, |source, destination| {
            rename_count += 1;
            if rename_count == 2 {
                Err(io::Error::other("injected publication failure"))
            } else {
                fs::rename(source, destination)
            }
        })
        .unwrap_err();

        assert!(error.to_string().contains("injected publication failure"));
        assert_eq!(fs::read_to_string(target.join("old")).unwrap(), "old");
        assert!(staged.join("new").exists());
    }

    #[test]
    fn test_publication_rollback_restores_superseded_environment() {
        let (_temp_dir, workspace_path) = create_test_workspace();
        let target = workspace_path.join(".venv");
        let staged = workspace_path.join(".venv-staged");
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("old"), "old").unwrap();
        fs::create_dir_all(&staged).unwrap();
        fs::write(staged.join("new"), "new").unwrap();

        let publication = PublishedPath::publish(&staged, &target).unwrap();
        assert_eq!(fs::read_to_string(target.join("new")).unwrap(), "new");

        publication.rollback().unwrap();

        assert_eq!(fs::read_to_string(target.join("old")).unwrap(), "old");
        assert!(!target.join("new").exists());
        assert!(!staged.exists());
    }

    // Test helper function to create a temporary workspace
    fn create_test_workspace() -> (TempDir, PathBuf) {
        let temp_dir =
            TempDir::new_in(env!("CARGO_MANIFEST_DIR")).expect("Failed to create temp dir");
        let workspace_path = temp_dir.path().to_path_buf();
        (temp_dir, workspace_path)
    }

    #[cfg(unix)]
    fn write_fake_runtime(root: &Path, name: &str, version: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;

        let path = root.join(name);
        let script = format!(
            r#"#!/bin/sh
case "$*" in
  *sys.executable*)
    printf '%s\n' "$0"
    ;;
  *cim-python-version*)
    echo "cim-python-version={version}"
    echo "cim-python-implementation=cpython-313"
    echo "cim-python-os=linux"
    echo "cim-python-architecture=x86_64"
    ;;
  *)
    echo "{version}"
    ;;
esac
"#
        );
        fs::write(&path, script).expect("failed to write fake Python");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755))
            .expect("failed to make fake Python executable");
        path
    }

    #[cfg(unix)]
    fn write_mutating_installer(
        root: &Path,
        name: &str,
        trigger: &str,
        mutation_source: &Path,
        replacement: &Path,
    ) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;

        let path = root.join(name);
        let script = format!(
            r#"#!/bin/sh
if [ "$1" = "-m" ] && [ "$2" = "venv" ]; then
  mkdir -p "$3/bin"
  cp "$0" "$3/bin/python3"
  chmod +x "$3/bin/python3"
  exit 0
fi
if [ "$1" = "-c" ]; then
  echo "cim-python-version=3.13.7"
  echo "cim-python-implementation=cpython-313"
  echo "cim-python-os=linux"
  echo "cim-python-architecture=x86_64"
  exit 0
fi
case "$*" in
  *"{trigger}"*)
    cp "{replacement}" "{source}"
    ;;
esac
exit 0
"#,
            trigger = trigger,
            replacement = replacement.display(),
            source = mutation_source.display(),
        );
        fs::write(&path, script).expect("failed to write mutating installer");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755))
            .expect("failed to make mutating installer executable");
        path
    }

    fn write_test_file(root: &Path, relative: &str, contents: &str) -> PathBuf {
        let path = root.join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("failed to create fixture directory");
        }
        fs::write(&path, contents).expect("failed to write fixture");
        path
    }

    fn python_dependencies_fixture(default: &str, profiles: &[(&str, &[&str])]) -> String {
        let mut yaml = String::from("profiles:\n");
        for (profile, packages) in profiles {
            yaml.push_str(&format!("  {}:\n    packages:\n", profile));
            for package in *packages {
                yaml.push_str(&format!("      - {}\n", package));
            }
        }
        yaml.push_str(&format!("default: {}\n", default));
        yaml
    }

    #[test]
    fn test_resolves_each_workspace_dependency_default_and_explicit_override() {
        let (_temp_dir, workspace_path) = create_test_workspace();
        write_test_file(
            &workspace_path,
            PYTHON_DEPS_FILE,
            &python_dependencies_fixture(
                "docs",
                &[
                    ("docs", &["sphinx", "shared"]),
                    ("dev", &["pytest", "shared"]),
                ],
            ),
        );
        write_test_file(
            &workspace_path,
            ".cim/target-overlays/base-python-dependencies.yml",
            &python_dependencies_fixture(
                "base",
                &[
                    ("base", &["base-tool", "shared"]),
                    ("dev", &["mypy", "shared"]),
                ],
            ),
        );
        let files =
            dsdk_cli::workspace::discover_dependency_files(&workspace_path, PYTHON_DEPS_FILE);

        let defaults = resolve_workspace_dependencies(&workspace_path, &files, None).unwrap();
        assert_eq!(defaults.packages, vec!["base-tool", "shared", "sphinx"]);
        assert!(defaults
            .selected_profile_labels
            .iter()
            .any(|label| label.starts_with("docs from python-dependencies.yml")));
        assert!(defaults.selected_profile_labels.iter().any(|label| {
            label.starts_with("base from .cim/target-overlays/base-python-dependencies.yml")
        }));

        let overridden =
            resolve_workspace_dependencies(&workspace_path, &files, Some("dev")).unwrap();
        assert_eq!(overridden.packages, vec!["mypy", "pytest", "shared"]);
        assert!(overridden
            .selected_profile_labels
            .iter()
            .all(|label| label.starts_with("dev from ")));
    }

    #[test]
    fn test_docs_resolution_aggregates_inherited_inputs_and_prefers_docs() {
        let (_temp_dir, workspace_path) = create_test_workspace();
        let primary = write_test_file(
            &workspace_path,
            PYTHON_DEPS_FILE,
            r#"profiles:
  docs:
    packages: [sphinx, shared]
    requirements: [requirements/primary.txt]
  dev:
    packages: [pytest]
default: dev
"#,
        );
        let inherited = write_test_file(
            &workspace_path,
            ".cim/target-overlays/base-python-dependencies.yml",
            r#"profiles:
  docs:
    packages: [mkdocs, shared]
    requirements: [requirements/inherited.txt]
  build:
    packages: [build-tool]
default: build
"#,
        );
        let root = write_test_file(
            &workspace_path,
            ".cim/target-overlays/root-python-dependencies.yml",
            r#"profiles:
  foundation:
    packages: [root-tool]
default: foundation
"#,
        );
        write_test_file(
            &workspace_path,
            "requirements/primary.txt",
            "primary-dependency==1\n",
        );
        write_test_file(
            &workspace_path,
            "requirements/inherited.txt",
            "inherited-dependency==1\n",
        );

        let resolved =
            resolve_workspace_docs_dependencies(&workspace_path, &[primary, inherited, root])
                .unwrap();

        assert_eq!(
            resolved.packages,
            vec!["mkdocs", "root-tool", "shared", "sphinx"]
        );
        assert_eq!(
            resolved.requirements_files,
            vec![
                workspace_path.join("requirements/inherited.txt"),
                workspace_path.join("requirements/primary.txt")
            ]
        );
        assert_eq!(resolved.dependency_plan.requirements().len(), 6);
        assert_eq!(
            resolved
                .selected_profile_labels
                .iter()
                .filter(|label| label.starts_with("docs from "))
                .count(),
            2
        );
        assert!(resolved
            .selected_profile_labels
            .iter()
            .any(|label| label.starts_with("foundation from ")));
    }

    #[test]
    fn test_docs_rejects_existing_malformed_dependency_file() {
        let (_temp_dir, workspace_path) = create_test_workspace();
        write_test_file(
            &workspace_path,
            PYTHON_DEPS_FILE,
            "profiles:\n  docs: [unterminated\n",
        );

        let error = ensure_docs_dependencies(
            &workspace_path,
            None,
            Some("3.13"),
            config::PythonBackend::Pip,
        )
        .unwrap_err()
        .to_string();

        assert!(error.contains("Could not resolve workspace Python dependencies"));
        assert!(error.contains(PYTHON_DEPS_FILE));
        assert!(!error.contains("CIM documentation defaults"));
        assert!(!workspace_path.join(".venv").exists());
    }

    #[test]
    fn test_explicit_profile_must_exist_in_every_dependency_file() {
        let (_temp_dir, workspace_path) = create_test_workspace();
        let primary = write_test_file(
            &workspace_path,
            PYTHON_DEPS_FILE,
            &python_dependencies_fixture("docs", &[("docs", &["sphinx"])]),
        );
        let inherited_one = write_test_file(
            &workspace_path,
            ".cim/target-overlays/base-python-dependencies.yml",
            &python_dependencies_fixture("base", &[("base", &["base-tool"])]),
        );
        let inherited_two = write_test_file(
            &workspace_path,
            ".cim/target-overlays/root-python-dependencies.yml",
            &python_dependencies_fixture("root", &[("root", &["root-tool"])]),
        );

        let error = resolve_workspace_dependencies(
            &workspace_path,
            &[primary, inherited_one, inherited_two],
            Some("dev"),
        )
        .unwrap_err()
        .to_string();

        assert!(error.contains("profile(s) not found: dev"));
        assert!(error.contains("python-dependencies.yml"));
        assert!(error.contains("base-python-dependencies.yml"));
        assert!(error.contains("root-python-dependencies.yml"));
    }

    #[test]
    fn test_workspace_resolver_uses_one_deduplicated_input_list() {
        let (_temp_dir, workspace_path) = create_test_workspace();
        let dependency_file = write_test_file(
            &workspace_path,
            PYTHON_DEPS_FILE,
            r#"profiles:
  docs:
    packages:
      - zed
      - alpha
      - alpha
    requirements:
      - requirements/base.txt
      - requirements/base.txt
      - requirements/other.txt
default: docs
"#,
        );
        write_test_file(
            &workspace_path,
            "requirements/base.txt",
            "-r \"nested/common requirements.txt\"\n--constraint=constraints.txt\n",
        );
        write_test_file(
            &workspace_path,
            "requirements/other.txt",
            "--requirement=\"nested/common requirements.txt\"\n",
        );
        write_test_file(
            &workspace_path,
            "requirements/nested/common requirements.txt",
            "private-package @ https://user:secret@example.invalid/archive.whl\n",
        );
        write_test_file(
            &workspace_path,
            "requirements/constraints.txt",
            "urllib3<3\n",
        );

        let resolved =
            resolve_workspace_dependencies(&workspace_path, &[dependency_file], None).unwrap();
        let args = build_workspace_resolver_args(&resolved);

        assert_eq!(&args[..2], ["alpha", "zed"]);
        assert_eq!(
            args.iter()
                .filter(|argument| argument.as_str() == "-r")
                .count(),
            2
        );
        assert_eq!(resolved.requirements_files.len(), 2);
        assert_eq!(
            resolved
                .dependency_plan
                .requirements()
                .iter()
                .filter(|requirement| matches!(
                    requirement,
                    NormalizedRequirement::RequirementsFile { .. }
                ))
                .count(),
            4
        );
        assert!(!format!("{:?}", resolved.dependency_plan).contains("user:secret"));
    }

    #[test]
    fn test_requirement_validation_reports_all_top_level_and_nested_missing_files() {
        let (_temp_dir, workspace_path) = create_test_workspace();
        let dependency_file = write_test_file(
            &workspace_path,
            PYTHON_DEPS_FILE,
            r#"profiles:
  docs:
    requirements:
      - requirements/missing-top.txt
      - requirements/base.txt
default: docs
"#,
        );
        write_test_file(
            &workspace_path,
            "requirements/base.txt",
            "-r missing-nested.txt\n-c missing-constraints.txt\n",
        );

        let error = resolve_workspace_dependencies(&workspace_path, &[dependency_file], None)
            .unwrap_err()
            .to_string();

        assert!(error.contains("requirements/missing-top.txt"));
        assert!(error.contains("missing-nested.txt"));
        assert!(error.contains("missing-constraints.txt"));
    }

    #[test]
    fn test_dependency_fingerprint_changes_when_nested_requirement_changes() {
        let (_temp_dir, workspace_path) = create_test_workspace();
        let dependency_file = write_test_file(
            &workspace_path,
            PYTHON_DEPS_FILE,
            r#"profiles:
  docs:
    requirements:
      - requirements/base.txt
default: docs
"#,
        );
        write_test_file(
            &workspace_path,
            "requirements/base.txt",
            "--requirement nested.txt\n",
        );
        let nested = write_test_file(&workspace_path, "requirements/nested.txt", "example==1.0\n");

        let first = resolve_workspace_dependencies(
            &workspace_path,
            std::slice::from_ref(&dependency_file),
            None,
        )
        .unwrap();
        fs::write(&nested, "example==2.0\n").expect("failed to change nested requirement");
        let second =
            resolve_workspace_dependencies(&workspace_path, &[dependency_file], None).unwrap();

        assert_ne!(
            first.dependency_plan.fingerprint(),
            second.dependency_plan.fingerprint()
        );
    }

    #[test]
    fn test_local_directory_content_changes_dependency_fingerprint() {
        let (_temp_dir, workspace_path) = create_test_workspace();
        let dependency_file = write_test_file(
            &workspace_path,
            PYTHON_DEPS_FILE,
            r#"profiles:
  docs:
    requirements:
      - requirements/base.txt
default: docs
"#,
        );
        write_test_file(
            &workspace_path,
            "requirements/base.txt",
            "package @ ./local-package\n",
        );
        let package_file = write_test_file(
            &workspace_path,
            "local-package/src/example.py",
            "VALUE = 1\n",
        );

        let first = resolve_workspace_dependencies(
            &workspace_path,
            std::slice::from_ref(&dependency_file),
            None,
        )
        .unwrap();
        fs::write(&package_file, "VALUE = 2\n").expect("failed to change local package");
        let second =
            resolve_workspace_dependencies(&workspace_path, &[dependency_file], None).unwrap();

        assert_ne!(
            first.dependency_plan.fingerprint(),
            second.dependency_plan.fingerprint()
        );
        assert!(
            !format!("{:?}", first.dependency_plan).contains(&workspace_path.display().to_string())
        );
        assert!(!format!("{:?}", first.dependency_plan).contains("VALUE = 1"));
    }

    #[test]
    fn test_identical_local_directory_content_has_identical_dependency_fingerprint() {
        let (_first_temp_dir, first_workspace) = create_test_workspace();
        let first_dependency_file = write_test_file(
            &first_workspace,
            PYTHON_DEPS_FILE,
            r#"profiles:
  docs:
    requirements: [requirements/base.txt]
default: docs
"#,
        );
        write_test_file(
            &first_workspace,
            "requirements/base.txt",
            "./local-package\n",
        );
        write_test_file(&first_workspace, "local-package/a.txt", "alpha\n");
        write_test_file(&first_workspace, "local-package/nested/b.txt", "beta\n");

        let (_second_temp_dir, second_workspace) = create_test_workspace();
        let second_dependency_file = write_test_file(
            &second_workspace,
            PYTHON_DEPS_FILE,
            r#"profiles:
  docs:
    requirements: [requirements/base.txt]
default: docs
"#,
        );
        write_test_file(
            &second_workspace,
            "requirements/base.txt",
            "./local-package\n",
        );
        write_test_file(&second_workspace, "local-package/nested/b.txt", "beta\n");
        write_test_file(&second_workspace, "local-package/a.txt", "alpha\n");

        let first =
            resolve_workspace_dependencies(&first_workspace, &[first_dependency_file], None)
                .unwrap();
        let second =
            resolve_workspace_dependencies(&second_workspace, &[second_dependency_file], None)
                .unwrap();

        assert_eq!(
            first.dependency_plan.fingerprint(),
            second.dependency_plan.fingerprint()
        );
    }

    #[test]
    fn test_editable_local_sources_reject_shared_workspace_environment() {
        let (_temp_dir, workspace_path) = create_test_workspace();
        let dependency_file = write_test_file(
            &workspace_path,
            PYTHON_DEPS_FILE,
            r#"profiles:
  docs:
    requirements: [requirements/base.txt]
default: docs
"#,
        );
        fs::create_dir_all(workspace_path.join("local-package")).unwrap();
        write_test_file(
            &workspace_path,
            "local-package/pyproject.toml",
            "[build-system]\n",
        );
        let absolute = workspace_path.join("local-package");
        let mut resolved = None;
        for requirement in [
            "-e ./local-package".to_string(),
            "--editable ./local-package".to_string(),
            "-e=./local-package".to_string(),
            "-e./local-package".to_string(),
            "--editable=./local-package".to_string(),
            format!("-e {}", absolute.display()),
        ] {
            write_test_file(
                &workspace_path,
                "requirements/base.txt",
                &format!("{requirement}\n"),
            );
            resolved = Some(
                resolve_workspace_dependencies(
                    &workspace_path,
                    std::slice::from_ref(&dependency_file),
                    None,
                )
                .unwrap(),
            );
            assert!(!resolved.as_ref().unwrap().is_shareable());
        }
        let resolved = resolved.unwrap();
        assert!(!resolved.is_shareable());
        let error = install_resolved_workspace_dependencies(
            &workspace_path,
            &PipInstallOptions {
                force: false,
                symlink: true,
                profile_override: None,
                mirror_path: &workspace_path,
                direnv_cfg: None,
                python_version: None,
                python_backend: config::PythonBackend::Pip,
                cert_validation: None,
            },
            &resolved,
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("editable local sources"));
        assert!(error.contains("without `--symlink`"));
        assert!(error.contains("direct workspace environment"));
        assert!(!format!("{:?}", resolved.dependency_plan)
            .contains(&workspace_path.display().to_string()));
    }

    #[test]
    fn test_resolves_supported_non_editable_local_distribution_forms() {
        let (_temp_dir, workspace_path) = create_test_workspace();
        let dependency_file = write_test_file(
            &workspace_path,
            PYTHON_DEPS_FILE,
            r#"profiles:
  docs:
    requirements: [requirements/base.txt]
default: docs
"#,
        );
        write_test_file(
            &workspace_path,
            "local-package/pyproject.toml",
            "[build-system]\n",
        );
        let absolute = workspace_path.join("local-package");
        for requirement in [
            "./local-package".to_string(),
            absolute.display().to_string(),
            format!("file://{}", absolute.display()),
            "package @ ./local-package".to_string(),
            "package@./local-package".to_string(),
            format!("package @ file://{}", absolute.display()),
        ] {
            write_test_file(
                &workspace_path,
                "requirements/base.txt",
                &format!("{requirement}\n"),
            );
            let resolved = resolve_workspace_dependencies(
                &workspace_path,
                std::slice::from_ref(&dependency_file),
                None,
            )
            .unwrap();

            assert_eq!(
                resolved.dependency_plan.requirements().len(),
                2,
                "failed to fingerprint {requirement}"
            );
            assert!(resolved.is_shareable());
        }
    }

    #[test]
    fn test_inline_and_find_links_local_sources_affect_fingerprint() {
        let (_temp_dir, workspace_path) = create_test_workspace();
        let dependency_file = write_test_file(
            &workspace_path,
            PYTHON_DEPS_FILE,
            r#"profiles:
  docs:
    packages: [./local-package]
    requirements: [requirements/base.txt]
default: docs
"#,
        );
        let source_file =
            write_test_file(&workspace_path, "local-package/__init__.py", "VALUE = 1\n");
        write_test_file(&workspace_path, "wheelhouse/example.whl", "wheel-one");
        write_test_file(
            &workspace_path,
            "requirements/base.txt",
            "--find-links ./wheelhouse\nexample==1\n",
        );

        let first = resolve_workspace_dependencies(
            &workspace_path,
            std::slice::from_ref(&dependency_file),
            None,
        )
        .unwrap();
        fs::write(&source_file, "VALUE = 2\n").unwrap();
        let changed_package = resolve_workspace_dependencies(
            &workspace_path,
            std::slice::from_ref(&dependency_file),
            None,
        )
        .unwrap();
        assert_ne!(
            first.dependency_plan.fingerprint(),
            changed_package.dependency_plan.fingerprint()
        );

        fs::write(workspace_path.join("wheelhouse/example.whl"), "wheel-two").unwrap();
        let changed_wheel =
            resolve_workspace_dependencies(&workspace_path, &[dependency_file], None).unwrap();
        assert_ne!(
            changed_package.dependency_plan.fingerprint(),
            changed_wheel.dependency_plan.fingerprint()
        );
    }

    #[test]
    fn test_remote_requirements_are_not_local_distribution_sources() {
        let (_temp_dir, workspace_path) = create_test_workspace();
        let dependency_file = write_test_file(
            &workspace_path,
            PYTHON_DEPS_FILE,
            r#"profiles:
  docs:
    requirements: [requirements/base.txt]
default: docs
"#,
        );
        fs::create_dir_all(workspace_path.join("requests")).unwrap();
        write_test_file(
            &workspace_path,
            "requirements/base.txt",
            "requests[security]\narchive @ https://example.invalid/archive.whl\n",
        );

        let resolved =
            resolve_workspace_dependencies(&workspace_path, &[dependency_file], None).unwrap();

        assert!(resolved.is_shareable());
        assert_eq!(resolved.dependency_plan.requirements().len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn test_local_distribution_fingerprint_tracks_symlink_target() {
        use std::os::unix::fs::symlink;

        let (_temp_dir, workspace_path) = create_test_workspace();
        let target_file = write_test_file(&workspace_path, "target-one/content.txt", "original\n");
        fs::create_dir_all(workspace_path.join("target-two")).unwrap();
        let link = workspace_path.join("package-link");
        symlink("target-one", &link).unwrap();

        let first = fingerprint_local_distribution(&link).unwrap();
        fs::write(&target_file, "changed\n").unwrap();
        let changed_content = fingerprint_local_distribution(&link).unwrap();
        fs::remove_file(&link).unwrap();
        symlink("target-two", &link).unwrap();
        let changed_target = fingerprint_local_distribution(&link).unwrap();

        assert_ne!(first, changed_content);
        assert_ne!(changed_content, changed_target);
    }

    #[test]
    fn test_local_distribution_fingerprint_ignores_cim_transaction_artifacts() {
        let (_temp_dir, workspace_path) = create_test_workspace();
        write_test_file(&workspace_path, "package/source.py", "VALUE = 1\n");
        let first = fingerprint_local_distribution(&workspace_path).unwrap();

        fs::create_dir_all(workspace_path.join(".cim/docs/.venv")).unwrap();
        fs::create_dir_all(workspace_path.join("..venv.cim-backup-123")).unwrap();
        fs::write(
            workspace_path.join("..venv.cim-backup-123/installed.txt"),
            "generated",
        )
        .unwrap();
        let second = fingerprint_local_distribution(&workspace_path).unwrap();

        assert_eq!(first, second);
    }

    #[test]
    fn test_installed_python_resolution_never_falls_back_from_pin() {
        let err = ResolvedPythonBackend::resolve_with(
            config::PythonBackend::Pip,
            Some("99.99"),
            None,
            None,
            None,
        )
        .unwrap_err();

        assert!(err.to_string().contains("Python 99.99 is required"));
        assert!(err
            .to_string()
            .contains("no matching installed interpreter was found"));
    }

    #[test]
    fn test_pinned_venv_creation_uses_requested_host_version() {
        let host_python = PathBuf::from(python_command());
        let host_version = read_python_version(&host_python).unwrap();
        let parsed = config::parse_python_version_pin(&host_version).unwrap();
        let request = format!("{}.{}", parsed.0, parsed.1);
        let (_temp_dir, workspace_path) = create_test_workspace();
        let venv_dir = workspace_path.join(".venv");

        let (backend, plan) = build_python_environment_plan(
            PythonEnvironmentScope::Workspace,
            venv_dir.clone(),
            Some(&request),
            config::PythonBackend::Pip,
            &[],
            DependencyPlan::default(),
            Some(&workspace_path),
        )
        .unwrap();
        update_direct_environment(
            &backend,
            &plan,
            &[],
            &workspace_path,
            None,
            false,
            || Ok(()),
        )
        .unwrap();

        let venv_version = read_python_version(&get_venv_python_path(&venv_dir)).unwrap();
        assert!(python_version_matches(&venv_version, &request).unwrap());
        assert_eq!(
            inspect_existing_environment(&plan, false).unwrap(),
            ExistingEnvironmentDisposition::Matching
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_stdlib_backend_reports_python_stdout_on_creation_failure() {
        use std::os::unix::fs::PermissionsExt;

        let (_temp_dir, workspace_path) = create_test_workspace();
        let fake_python = workspace_path.join("python");
        fs::write(
            &fake_python,
            "#!/bin/sh\necho 'ensurepip is not available for this interpreter'\nexit 1\n",
        )
        .unwrap();
        fs::set_permissions(&fake_python, fs::Permissions::from_mode(0o755)).unwrap();
        let backend = ResolvedPythonBackend::Pip {
            python: fake_python,
        };

        let err = backend
            .create_venv(&workspace_path.join(".venv"))
            .unwrap_err();

        assert!(err.to_string().contains("ensurepip is not available"));
    }

    #[cfg(unix)]
    #[test]
    fn test_workspace_install_reuses_existing_symlink_until_forced_local() {
        let (_temp_dir, workspace_path) = create_test_workspace();
        let (_mirror_temp_dir, mirror_path) = create_test_workspace();
        let resolved = ResolvedWorkspaceDependencies::empty();
        let shared_options = PipInstallOptions {
            force: false,
            symlink: true,
            profile_override: None,
            mirror_path: &mirror_path,
            direnv_cfg: None,
            python_version: None,
            python_backend: config::PythonBackend::Pip,
            cert_validation: None,
        };

        install_resolved_workspace_dependencies(&workspace_path, &shared_options, &resolved)
            .unwrap();
        let workspace_venv = workspace_path.join(".venv");
        assert!(fs::symlink_metadata(&workspace_venv)
            .unwrap()
            .file_type()
            .is_symlink());

        install_resolved_workspace_dependencies(
            &workspace_path,
            &PipInstallOptions {
                force: false,
                symlink: false,
                profile_override: None,
                mirror_path: &mirror_path,
                direnv_cfg: None,
                python_version: None,
                python_backend: config::PythonBackend::Pip,
                cert_validation: None,
            },
            &resolved,
        )
        .unwrap();
        assert!(fs::symlink_metadata(&workspace_venv)
            .unwrap()
            .file_type()
            .is_symlink());

        install_resolved_workspace_dependencies(
            &workspace_path,
            &PipInstallOptions {
                force: true,
                symlink: false,
                profile_override: None,
                mirror_path: &mirror_path,
                direnv_cfg: None,
                python_version: None,
                python_backend: config::PythonBackend::Pip,
                cert_validation: None,
            },
            &resolved,
        )
        .unwrap();
        assert!(!fs::symlink_metadata(&workspace_venv)
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(dsdk_cli::workspace::venv_is_deeply_functional(
            &workspace_venv
        ));
    }

    #[cfg(unix)]
    #[test]
    fn test_workspace_install_preserves_unexpected_symlink_without_force() {
        let (_temp_dir, workspace_path) = create_test_workspace();
        let (_mirror_temp_dir, mirror_path) = create_test_workspace();
        let unexpected_target = workspace_path.join("old-shared-environment");
        fs::create_dir_all(&unexpected_target).unwrap();
        let workspace_venv = workspace_path.join(".venv");
        std::os::unix::fs::symlink(&unexpected_target, &workspace_venv).unwrap();

        let error = install_resolved_workspace_dependencies(
            &workspace_path,
            &PipInstallOptions {
                force: false,
                symlink: false,
                profile_override: None,
                mirror_path: &mirror_path,
                direnv_cfg: None,
                python_version: None,
                python_backend: config::PythonBackend::Pip,
                cert_validation: None,
            },
            &ResolvedWorkspaceDependencies::empty(),
        )
        .unwrap_err();

        assert!(error.to_string().contains("different shared environment"));
        assert_eq!(fs::read_link(&workspace_venv).unwrap(), unexpected_target);
    }

    #[test]
    fn test_is_container_environment_false() {
        // This test assumes we're not running in a container
        // In CI, this might need adjustment
        if !Path::new("/.dockerenv").exists()
            && std::env::var("container").is_err()
            && !fs::read_to_string("/proc/1/cgroup")
                .map(|content| content.contains("docker") || content.contains("containerd"))
                .unwrap_or(false)
        {
            assert!(!is_container_environment());
        }
    }

    #[test]
    fn test_detect_os_and_distro() {
        let (os_key, distro, version) = detect_os_and_distro();

        // Should return valid strings, not empty
        assert!(!os_key.is_empty());
        assert!(!distro.is_empty());
        assert!(!version.is_empty());

        // OS key should be one of the expected types (may include architecture)
        assert!(
            os_key.starts_with("linux-")
                || matches!(os_key.as_str(), "macos" | "windows" | "unknown")
        );

        // On Linux, architecture should be included
        #[cfg(target_os = "linux")]
        {
            assert!(os_key.starts_with("linux-"));
            assert!(os_key.contains(std::env::consts::ARCH));
        }

        // On macOS, should be just "macos"
        #[cfg(target_os = "macos")]
        {
            assert_eq!(os_key, "macos");
            assert_eq!(version, "any");
        }
    }

    #[test]
    fn test_venv_path_helpers() {
        let (_temp_dir, workspace_path) = create_test_workspace();
        let venv_dir = workspace_path.join(".venv");

        assert!(!dsdk_cli::workspace::venv_dir_is_functional(&venv_dir));

        fs::create_dir_all(&venv_dir).expect("Failed to create .venv");
        assert!(!dsdk_cli::workspace::venv_dir_is_functional(&venv_dir));

        let bin_dir = get_venv_bin_dir(&venv_dir);
        fs::create_dir_all(&bin_dir).expect("Failed to create bin dir");
        let python_exe = get_venv_python_path(&venv_dir);
        fs::write(&python_exe, "").expect("Failed to create python");
        assert!(dsdk_cli::workspace::venv_dir_is_functional(&venv_dir));
    }

    #[test]
    fn test_created_venv_python_has_virtual_env_set() {
        let (_temp_dir, workspace_path) = create_test_workspace();
        let backend =
            ResolvedPythonBackend::resolve(config::PythonBackend::Pip, None, Some(&workspace_path))
                .unwrap();

        backend
            .create_venv(&workspace_path)
            .expect("Failed to create virtual environment");

        let venv_python = get_venv_python_path(&workspace_path);
        let output = std::process::Command::new(&venv_python)
            .args(["-c", "import sys; assert sys.prefix != sys.base_prefix"])
            .output()
            .expect("Failed to assert Python prefix");

        assert!(output.status.success());
    }

    #[cfg(unix)]
    #[test]
    fn test_planned_in_place_repair_fixes_dangling_interpreter() {
        let (_temp_dir, workspace_path) = create_test_workspace();
        let venv_dir = workspace_path.join(".venv");
        let (backend, plan) = build_python_environment_plan(
            PythonEnvironmentScope::Mirror,
            venv_dir.clone(),
            None,
            config::PythonBackend::Pip,
            &[],
            DependencyPlan::default(),
            Some(&workspace_path),
        )
        .unwrap();
        update_direct_environment(
            &backend,
            &plan,
            &[],
            &workspace_path,
            None,
            false,
            || Ok(()),
        )
        .unwrap();
        let preserved_marker = venv_dir.join("preserved");
        fs::write(&preserved_marker, "installed packages remain").unwrap();

        let python_exe = get_venv_python_path(&venv_dir);
        fs::remove_file(&python_exe).expect("Failed to remove interpreter");
        std::os::unix::fs::symlink("/nonexistent/python3", &python_exe)
            .expect("Failed to create dangling symlink fixture");
        assert_eq!(
            inspect_existing_environment(&plan, false).unwrap(),
            ExistingEnvironmentDisposition::MissingOrBroken
        );

        assert!(try_in_place_pip_repair_with_plan(
            &venv_dir, &backend, &plan
        ));
        assert_eq!(
            fs::read_to_string(preserved_marker).unwrap(),
            "installed packages remain"
        );
        assert!(dsdk_cli::workspace::venv_is_deeply_functional(&venv_dir));
        assert_eq!(
            inspect_existing_environment(&plan, false).unwrap(),
            ExistingEnvironmentDisposition::LegacyCompatible
        );
    }
}
