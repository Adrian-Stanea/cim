// Copyright (c) 2026 Analog Devices, Inc.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
//
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Pure primitives for describing and comparing Python environments.
//!
//! This module intentionally performs no file-system or subprocess work. Callers can
//! inspect their current environment, build a [`PythonEnvironmentRequest`], and use the
//! resulting [`PythonEnvironmentPlan`] to decide what work needs to happen.

use dsdk_cli::config::PythonBackend;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

const STATE_FORMAT_VERSION: u32 = 2;
const PATH_IDENTITY_DOMAIN: &[u8] = b"cim/python-environment/path/v1";
const DEPENDENCY_IDENTITY_DOMAIN: &[u8] = b"cim/python-environment/dependencies/v1";
const ENVIRONMENT_IDENTITY_DOMAIN: &[u8] = b"cim/python-environment/identity/v2";

/// The kind of Python environment being planned.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PythonEnvironmentScope {
    /// A regular workspace-owned virtual environment.
    Workspace,
    /// A mirror virtual environment shared by multiple workspaces.
    Mirror,
    /// An isolated virtual environment belonging to one repository.
    Repository,
}

impl PythonEnvironmentScope {
    fn tag(self) -> &'static str {
        match self {
            Self::Workspace => "workspace",
            Self::Mirror => "mirror",
            Self::Repository => "repository",
        }
    }
}

/// A normalized dependency input used when calculating a dependency fingerprint.
///
/// Requirements files are represented by a stable logical path and a fingerprint of
/// their contents so this planning layer never needs to read the file system.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum NormalizedRequirement {
    /// An inline Python package requirement.
    Package { requirement: String },
    /// A requirements file identified by its logical path and content fingerprint.
    RequirementsFile {
        path: PathBuf,
        content_fingerprint: String,
    },
}

impl NormalizedRequirement {
    /// Create a normalized inline package requirement.
    pub fn package(requirement: impl Into<String>) -> Self {
        Self::Package {
            requirement: requirement.into().trim().to_owned(),
        }
    }

    /// Create a requirements-file dependency from a caller-provided content fingerprint.
    ///
    /// The path should be workspace-relative or otherwise stable and should not contain
    /// credentials. It is used only as fingerprint input and is never copied into a
    /// serialized [`PythonEnvironmentState`].
    pub fn requirements_file(
        path: impl Into<PathBuf>,
        content_fingerprint: impl Into<String>,
    ) -> Self {
        Self::RequirementsFile {
            path: path.into(),
            content_fingerprint: content_fingerprint.into().trim().to_ascii_lowercase(),
        }
    }

    fn canonical(&self) -> Option<Self> {
        match self {
            Self::Package { requirement } => {
                let requirement = requirement.trim();
                (!requirement.is_empty()).then(|| Self::package(requirement))
            }
            Self::RequirementsFile {
                path,
                content_fingerprint,
            } => {
                let fingerprint = content_fingerprint.trim().to_ascii_lowercase();
                (!path.as_os_str().is_empty() && !fingerprint.is_empty()).then(|| {
                    Self::requirements_file(path.components().collect::<PathBuf>(), fingerprint)
                })
            }
        }
    }
}

/// A deterministic set of normalized inputs that define a Python dependency plan.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DependencyPlan {
    requirements: Vec<NormalizedRequirement>,
}

impl DependencyPlan {
    /// Build a plan, removing duplicate and empty normalized requirements.
    pub fn new(requirements: impl IntoIterator<Item = NormalizedRequirement>) -> Self {
        let mut plan = Self::default();
        for requirement in requirements {
            plan.push(requirement);
        }
        plan
    }

    /// Build a plan from inline package requirements.
    pub fn from_packages(packages: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self::new(packages.into_iter().map(NormalizedRequirement::package))
    }

    /// Add a normalized requirement to the plan.
    pub fn push(&mut self, requirement: NormalizedRequirement) {
        let Some(requirement) = requirement.canonical() else {
            return;
        };

        if let Err(position) = self.requirements.binary_search(&requirement) {
            self.requirements.insert(position, requirement);
        }
    }

    /// Return the requirements in their deterministic normalized order.
    pub fn requirements(&self) -> &[NormalizedRequirement] {
        &self.requirements
    }

    /// Return whether the plan contains no dependency inputs.
    pub fn is_empty(&self) -> bool {
        self.requirements.is_empty()
    }

    /// Calculate a deterministic, content-addressed dependency fingerprint.
    ///
    /// No requirement path or package text is present in the returned value.
    pub fn fingerprint(&self) -> String {
        let mut inputs = vec![DEPENDENCY_IDENTITY_DOMAIN.to_vec()];

        for requirement in self.canonical_requirements() {
            match requirement {
                NormalizedRequirement::Package { requirement } => {
                    inputs.push(framed_hash_input(&[b"package", requirement.as_bytes()]));
                }
                NormalizedRequirement::RequirementsFile {
                    path,
                    content_fingerprint,
                } => {
                    inputs.push(framed_hash_input(&[
                        b"requirements_file",
                        &path_bytes(&path),
                        content_fingerprint.as_bytes(),
                    ]));
                }
            }
        }

        sha256_hex_inputs(inputs.iter().map(Vec::as_slice))
    }

    fn canonical_requirements(&self) -> Vec<NormalizedRequirement> {
        Self::new(self.requirements.iter().cloned()).requirements
    }
}

/// A backend selected from a configured [`PythonBackend`] policy.
///
/// Unlike the policy, this value cannot represent `auto`: resolution must choose
/// either pip or uv before a runtime can be used in an environment plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EffectivePythonBackend {
    /// Use Python's standard `venv` and `pip` tooling.
    Pip,
    /// Use uv for virtual environments and package installation.
    Uv,
}

impl EffectivePythonBackend {
    fn tag(self) -> &'static str {
        match self {
            Self::Pip => "pip",
            Self::Uv => "uv",
        }
    }
}

impl TryFrom<PythonBackend> for EffectivePythonBackend {
    type Error = UnresolvedPythonBackendError;

    fn try_from(policy: PythonBackend) -> Result<Self, Self::Error> {
        match policy {
            PythonBackend::Auto => Err(UnresolvedPythonBackendError),
            PythonBackend::Pip => Ok(Self::Pip),
            PythonBackend::Uv => Ok(Self::Uv),
        }
    }
}

impl From<EffectivePythonBackend> for PythonBackend {
    fn from(backend: EffectivePythonBackend) -> Self {
        match backend {
            EffectivePythonBackend::Pip => Self::Pip,
            EffectivePythonBackend::Uv => Self::Uv,
        }
    }
}

/// Error returned when a policy has not resolved to a concrete backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnresolvedPythonBackendError;

impl std::fmt::Display for UnresolvedPythonBackendError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("the Python backend policy is still 'auto'")
    }
}

impl std::error::Error for UnresolvedPythonBackendError {}

/// Runtime facts resolved by the caller without relying on this pure planner.
///
/// The interpreter executable is retained for execution by callers, but it is not part
/// of the environment identity and is never serialized into persistent state.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ResolvedPythonRuntime {
    effective_backend: EffectivePythonBackend,
    actual_python_version: String,
    implementation_tag: String,
    os: String,
    architecture: String,
    interpreter_executable: PathBuf,
}

impl ResolvedPythonRuntime {
    /// Create a resolved runtime from a concrete backend policy and caller-provided facts.
    ///
    /// [`PythonBackend::Auto`] is rejected because callers must resolve it to pip or uv
    /// before constructing a runtime.
    pub fn new(
        effective_backend: PythonBackend,
        actual_python_version: impl Into<String>,
        implementation_tag: impl Into<String>,
        os: impl Into<String>,
        architecture: impl Into<String>,
        interpreter_executable: impl Into<PathBuf>,
    ) -> Result<Self, UnresolvedPythonBackendError> {
        Ok(Self {
            effective_backend: effective_backend.try_into()?,
            actual_python_version: actual_python_version.into().trim().to_owned(),
            implementation_tag: implementation_tag.into().trim().to_ascii_lowercase(),
            os: os.into().trim().to_ascii_lowercase(),
            architecture: architecture.into().trim().to_ascii_lowercase(),
            interpreter_executable: interpreter_executable.into(),
        })
    }

    /// Create a resolved runtime using an already-concrete backend.
    pub fn from_effective_backend(
        effective_backend: EffectivePythonBackend,
        actual_python_version: impl Into<String>,
        implementation_tag: impl Into<String>,
        os: impl Into<String>,
        architecture: impl Into<String>,
        interpreter_executable: impl Into<PathBuf>,
    ) -> Self {
        Self {
            effective_backend,
            actual_python_version: actual_python_version.into().trim().to_owned(),
            implementation_tag: implementation_tag.into().trim().to_ascii_lowercase(),
            os: os.into().trim().to_ascii_lowercase(),
            architecture: architecture.into().trim().to_ascii_lowercase(),
            interpreter_executable: interpreter_executable.into(),
        }
    }

    /// Return the concrete backend selected for this runtime.
    pub fn effective_backend(&self) -> EffectivePythonBackend {
        self.effective_backend
    }

    /// Return the interpreter's actual Python version.
    pub fn actual_python_version(&self) -> &str {
        &self.actual_python_version
    }

    /// Return the normalized Python implementation tag.
    pub fn implementation_tag(&self) -> &str {
        &self.implementation_tag
    }

    /// Return the normalized operating-system identifier.
    pub fn os(&self) -> &str {
        &self.os
    }

    /// Return the normalized CPU architecture identifier.
    pub fn architecture(&self) -> &str {
        &self.architecture
    }

    /// Return the caller-resolved interpreter executable path.
    pub fn interpreter_executable(&self) -> &Path {
        &self.interpreter_executable
    }
}

/// Side-effect-free inputs for planning a Python environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PythonEnvironmentRequest {
    scope: PythonEnvironmentScope,
    environment_path: PathBuf,
    requested_python_version: Option<String>,
    requested_backend: PythonBackend,
    resolved_runtime: ResolvedPythonRuntime,
    selected_profiles: Vec<String>,
    dependencies: DependencyPlan,
}

impl PythonEnvironmentRequest {
    /// Create a request from caller-resolved runtime facts without inspecting the system.
    pub fn new(
        scope: PythonEnvironmentScope,
        environment_path: impl Into<PathBuf>,
        requested_python_version: Option<String>,
        requested_backend: PythonBackend,
        resolved_runtime: ResolvedPythonRuntime,
        selected_profiles: impl IntoIterator<Item = impl Into<String>>,
        dependencies: DependencyPlan,
    ) -> Self {
        Self {
            scope,
            environment_path: environment_path.into(),
            requested_python_version: requested_python_version.and_then(normalize_optional_value),
            requested_backend,
            resolved_runtime,
            selected_profiles: normalized_selected_profiles(selected_profiles),
            dependencies,
        }
    }

    /// Return the requested environment scope.
    pub fn scope(&self) -> PythonEnvironmentScope {
        self.scope
    }

    /// Return the runtime path supplied for this environment.
    pub fn environment_path(&self) -> &Path {
        &self.environment_path
    }

    /// Return the lock/path utility identity for this environment's runtime path.
    ///
    /// This value is intentionally separate from the shared environment identity.
    pub fn environment_path_identity(&self) -> String {
        environment_path_identity(&self.environment_path)
    }

    /// Return the normalized requested Python version.
    pub fn requested_python_version(&self) -> Option<&str> {
        self.requested_python_version.as_deref()
    }

    /// Return the normalized requested Python version.
    ///
    /// This compatibility alias is equivalent to [`Self::requested_python_version`].
    pub fn python_version(&self) -> Option<&str> {
        self.requested_python_version()
    }

    /// Return the configured backend policy before automatic resolution.
    pub fn requested_backend(&self) -> PythonBackend {
        self.requested_backend
    }

    /// Return the caller-resolved runtime facts.
    pub fn resolved_runtime(&self) -> &ResolvedPythonRuntime {
        &self.resolved_runtime
    }

    /// Return selected dependency profile names in deterministic order.
    pub fn selected_profiles(&self) -> &[String] {
        &self.selected_profiles
    }

    /// Return the normalized dependency plan.
    pub fn dependencies(&self) -> &DependencyPlan {
        &self.dependencies
    }

    /// Produce a pure environment plan from this request.
    pub fn plan(&self) -> PythonEnvironmentPlan {
        PythonEnvironmentPlan::from_request(self)
    }
}

/// Stable, non-path-bearing identity for a planned Python environment.
///
/// The identity records every non-path input required to decide whether an environment
/// can be reused. Paths, including the interpreter executable, and raw dependencies are
/// deliberately absent.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PythonEnvironmentIdentity {
    scope: PythonEnvironmentScope,
    requested_python_version: Option<String>,
    actual_python_version: String,
    implementation_tag: String,
    os: String,
    architecture: String,
    effective_backend: EffectivePythonBackend,
    selected_profiles: Vec<String>,
    dependency_fingerprint: String,
    identity_fingerprint: String,
}

impl PythonEnvironmentIdentity {
    /// Return the environment scope.
    pub fn scope(&self) -> PythonEnvironmentScope {
        self.scope
    }

    /// Return the requested Python version, when one was supplied.
    pub fn requested_python_version(&self) -> Option<&str> {
        self.requested_python_version.as_deref()
    }

    /// Return the requested Python version, when one was supplied.
    ///
    /// This compatibility alias is equivalent to [`Self::requested_python_version`].
    pub fn python_version(&self) -> Option<&str> {
        self.requested_python_version()
    }

    /// Return the actual version of the resolved interpreter.
    pub fn actual_python_version(&self) -> &str {
        &self.actual_python_version
    }

    /// Return the Python implementation tag used to build the environment.
    pub fn implementation_tag(&self) -> &str {
        &self.implementation_tag
    }

    /// Return the target operating system.
    pub fn os(&self) -> &str {
        &self.os
    }

    /// Return the target CPU architecture.
    pub fn architecture(&self) -> &str {
        &self.architecture
    }

    /// Return the concrete backend used to build the environment.
    pub fn effective_backend(&self) -> EffectivePythonBackend {
        self.effective_backend
    }

    /// Return selected profile names in deterministic order.
    pub fn selected_profiles(&self) -> &[String] {
        &self.selected_profiles
    }

    /// Return the dependency plan fingerprint.
    pub fn dependency_fingerprint(&self) -> &str {
        &self.dependency_fingerprint
    }

    /// Return the composite fingerprint for all identity inputs.
    pub fn fingerprint(&self) -> &str {
        &self.identity_fingerprint
    }
}

/// The pure result of planning a Python environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PythonEnvironmentPlan {
    scope: PythonEnvironmentScope,
    environment_path: PathBuf,
    requested_backend: PythonBackend,
    resolved_runtime: ResolvedPythonRuntime,
    selected_profiles: Vec<String>,
    dependencies: DependencyPlan,
    identity: PythonEnvironmentIdentity,
    profile_override: Option<String>,
}

impl PythonEnvironmentPlan {
    fn from_request(request: &PythonEnvironmentRequest) -> Self {
        let dependency_fingerprint = request.dependencies.fingerprint();
        let requested_python_version = request.requested_python_version.clone();
        let runtime = &request.resolved_runtime;
        let profile_input = framed_hash_input(
            &request
                .selected_profiles
                .iter()
                .map(|profile| profile.as_bytes())
                .collect::<Vec<_>>(),
        );
        let identity_fingerprint = sha256_hex_inputs([
            ENVIRONMENT_IDENTITY_DOMAIN,
            request.scope.tag().as_bytes(),
            requested_python_version.as_deref().unwrap_or("").as_bytes(),
            runtime.actual_python_version.as_bytes(),
            runtime.implementation_tag.as_bytes(),
            runtime.os.as_bytes(),
            runtime.architecture.as_bytes(),
            runtime.effective_backend.tag().as_bytes(),
            &profile_input,
            dependency_fingerprint.as_bytes(),
        ]);
        let identity = PythonEnvironmentIdentity {
            scope: request.scope,
            requested_python_version,
            actual_python_version: runtime.actual_python_version.clone(),
            implementation_tag: runtime.implementation_tag.clone(),
            os: runtime.os.clone(),
            architecture: runtime.architecture.clone(),
            effective_backend: runtime.effective_backend,
            selected_profiles: request.selected_profiles.clone(),
            dependency_fingerprint,
            identity_fingerprint,
        };

        Self {
            scope: request.scope,
            environment_path: request.environment_path.clone(),
            requested_backend: request.requested_backend,
            resolved_runtime: request.resolved_runtime.clone(),
            selected_profiles: request.selected_profiles.clone(),
            dependencies: request.dependencies.clone(),
            identity,
            profile_override: None,
        }
    }

    /// Return the planned environment scope.
    pub fn scope(&self) -> PythonEnvironmentScope {
        self.scope
    }

    /// Return the runtime environment path retained for later execution code.
    ///
    /// This path is deliberately not part of [`PythonEnvironmentState`].
    pub fn environment_path(&self) -> &Path {
        &self.environment_path
    }

    /// Return the lock/path utility identity for this environment's runtime path.
    ///
    /// This value is not part of the shared environment identity or persisted state.
    pub fn environment_path_identity(&self) -> String {
        environment_path_identity(&self.environment_path)
    }

    /// Return the normalized requested Python version, when present.
    pub fn requested_python_version(&self) -> Option<&str> {
        self.identity.requested_python_version()
    }

    /// Return the configured backend policy before automatic resolution.
    pub fn requested_backend(&self) -> PythonBackend {
        self.requested_backend
    }

    /// Return the resolved runtime incorporated into this plan.
    pub fn resolved_runtime(&self) -> &ResolvedPythonRuntime {
        &self.resolved_runtime
    }

    /// Return selected dependency profile names in deterministic order.
    pub fn selected_profiles(&self) -> &[String] {
        &self.selected_profiles
    }

    /// Return the normalized dependencies used to build this plan.
    pub fn dependencies(&self) -> &DependencyPlan {
        &self.dependencies
    }

    /// Associate the command-line profile override that produced this plan.
    pub fn with_profile_override(mut self, profile_override: Option<String>) -> Self {
        self.profile_override = profile_override
            .map(|profile| profile.trim().to_string())
            .filter(|profile| !profile.is_empty());
        self
    }

    /// Return the path-independent identity generated for this plan.
    pub fn identity(&self) -> &PythonEnvironmentIdentity {
        &self.identity
    }

    /// Build serializable state for this exact plan.
    pub fn state(&self) -> PythonEnvironmentState {
        PythonEnvironmentState {
            format_version: STATE_FORMAT_VERSION,
            identity: self.identity.clone(),
            profile_override: self.profile_override.clone(),
        }
    }

    /// Return whether persisted state describes the same planned environment.
    pub fn matches_state(&self, state: &PythonEnvironmentState) -> bool {
        state.format_version == STATE_FORMAT_VERSION && state.identity == self.identity
    }
}

/// Persisted, path-independent Python environment state.
///
/// The serialized form contains schema information, descriptive non-path runtime
/// identity fields, selected profile names, and dependency/identity fingerprints. It
/// never includes environment or interpreter paths or raw dependency inputs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PythonEnvironmentState {
    format_version: u32,
    identity: PythonEnvironmentIdentity,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    profile_override: Option<String>,
}

impl PythonEnvironmentState {
    /// Create state from a path-independent environment identity.
    pub fn new(identity: PythonEnvironmentIdentity) -> Self {
        Self {
            format_version: STATE_FORMAT_VERSION,
            identity,
            profile_override: None,
        }
    }

    /// Return the state format version.
    pub fn format_version(&self) -> u32 {
        self.format_version
    }

    /// Return the planned environment identity.
    pub fn identity(&self) -> &PythonEnvironmentIdentity {
        &self.identity
    }

    /// Return the command-line profile override used to create the environment.
    pub fn profile_override(&self) -> Option<&str> {
        self.profile_override.as_deref()
    }

    /// Return whether this state uses the format supported by this build.
    pub fn is_current(&self) -> bool {
        self.format_version == STATE_FORMAT_VERSION
    }

    /// Serialize the state using the project's `noyalib` serializer.
    pub fn to_yaml(&self) -> Result<String, noyalib::Error> {
        noyalib::to_string(self)
    }

    /// Deserialize state using the project's `noyalib` serializer.
    pub fn from_yaml(serialized: &str) -> Result<Self, noyalib::Error> {
        noyalib::from_str(serialized)
    }
}

impl std::str::FromStr for PythonEnvironmentState {
    type Err = noyalib::Error;

    fn from_str(serialized: &str) -> Result<Self, Self::Err> {
        Self::from_yaml(serialized)
    }
}

/// Hash bytes into a lowercase SHA-256 fingerprint.
pub fn sha256_hex(input: impl AsRef<[u8]>) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input);
    format!("{:x}", hasher.finalize())
}

/// Hash a text value into a lowercase SHA-256 fingerprint.
pub fn sha256_text(input: &str) -> String {
    sha256_hex(input.as_bytes())
}

/// Calculate a stable identity for an environment path without exposing the path.
pub fn environment_path_identity(path: &Path) -> String {
    sha256_hex_inputs([PATH_IDENTITY_DOMAIN, &path_bytes(path)])
}

fn normalize_optional_value(value: String) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_owned())
}

fn normalized_selected_profiles(
    profiles: impl IntoIterator<Item = impl Into<String>>,
) -> Vec<String> {
    let mut profiles: Vec<_> = profiles
        .into_iter()
        .map(Into::into)
        .filter_map(normalize_optional_value)
        .collect();
    profiles.sort();
    profiles.dedup();
    profiles
}

fn sha256_hex_inputs<'a>(inputs: impl IntoIterator<Item = &'a [u8]>) -> String {
    let mut hasher = Sha256::new();
    for input in inputs {
        hasher.update((input.len() as u64).to_le_bytes());
        hasher.update(input);
    }
    format!("{:x}", hasher.finalize())
}

fn framed_hash_input(inputs: &[&[u8]]) -> Vec<u8> {
    let mut framed = Vec::new();
    for input in inputs {
        framed.extend_from_slice(&(input.len() as u64).to_le_bytes());
        framed.extend_from_slice(input);
    }
    framed
}

fn path_bytes(path: &Path) -> Vec<u8> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        path.as_os_str().as_bytes().to_vec()
    }

    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        path.as_os_str()
            .encode_wide()
            .flat_map(u16::to_le_bytes)
            .collect()
    }

    #[cfg(not(any(unix, windows)))]
    {
        path.as_os_str().to_string_lossy().into_owned().into_bytes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn package_plan(packages: &[&str]) -> DependencyPlan {
        DependencyPlan::from_packages(packages.iter().copied())
    }

    fn runtime(
        backend: PythonBackend,
        actual_version: &str,
        implementation: &str,
        os: &str,
        architecture: &str,
        executable: &str,
    ) -> ResolvedPythonRuntime {
        ResolvedPythonRuntime::new(
            backend,
            actual_version,
            implementation,
            os,
            architecture,
            executable,
        )
        .expect("concrete test backend should resolve")
    }

    fn plan(
        environment_path: &str,
        requested_version: Option<&str>,
        requested_backend: PythonBackend,
        resolved_runtime: ResolvedPythonRuntime,
        profiles: &[&str],
        dependencies: DependencyPlan,
    ) -> PythonEnvironmentPlan {
        PythonEnvironmentRequest::new(
            PythonEnvironmentScope::Workspace,
            environment_path,
            requested_version.map(str::to_owned),
            requested_backend,
            resolved_runtime,
            profiles.iter().copied(),
            dependencies,
        )
        .plan()
    }

    fn default_plan() -> PythonEnvironmentPlan {
        plan(
            "workspace/.venv",
            Some("3.12"),
            PythonBackend::Auto,
            runtime(
                PythonBackend::Pip,
                "3.12.8",
                "cpython-312",
                "linux",
                "x86_64",
                "/opt/python/3.12/bin/python3",
            ),
            &["default"],
            package_plan(&["pytest"]),
        )
    }

    #[test]
    fn hashes_text_deterministically() {
        assert_eq!(
            sha256_text("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn dependency_fingerprint_is_order_and_duplicate_independent() {
        let first = package_plan(&["pytest==8.3", "requests>=2", "pytest==8.3"]);
        let second = package_plan(&["requests>=2", "pytest==8.3"]);

        assert_eq!(first.fingerprint(), second.fingerprint());
        assert_eq!(first.requirements().len(), 2);
    }

    #[test]
    fn dependency_fingerprint_tracks_package_and_file_inputs() {
        let base = DependencyPlan::new([
            NormalizedRequirement::package("cffi==1.17"),
            NormalizedRequirement::requirements_file("requirements/base.txt", "abc123"),
        ]);
        let changed_package = DependencyPlan::new([
            NormalizedRequirement::package("cffi==1.18"),
            NormalizedRequirement::requirements_file("requirements/base.txt", "abc123"),
        ]);
        let changed_file = DependencyPlan::new([
            NormalizedRequirement::package("cffi==1.17"),
            NormalizedRequirement::requirements_file("requirements/base.txt", "def456"),
        ]);

        assert_ne!(base.fingerprint(), changed_package.fingerprint());
        assert_ne!(base.fingerprint(), changed_file.fingerprint());
    }

    #[test]
    fn auto_runtime_backend_is_rejected() {
        assert_eq!(
            ResolvedPythonRuntime::new(
                PythonBackend::Auto,
                "3.12.8",
                "cpython-312",
                "linux",
                "x86_64",
                "/usr/bin/python3",
            ),
            Err(UnresolvedPythonBackendError)
        );
    }

    #[test]
    fn environment_path_is_excluded_from_shared_identity() {
        let first = default_plan();
        let second = plan(
            "/home/alice/other/.venv",
            Some("3.12"),
            PythonBackend::Auto,
            runtime(
                PythonBackend::Pip,
                "3.12.8",
                "cpython-312",
                "linux",
                "x86_64",
                "/opt/python/3.12/bin/python3",
            ),
            &["default"],
            package_plan(&["pytest"]),
        );

        assert_eq!(first.identity(), second.identity());
        assert_eq!(first.state(), second.state());
        assert_ne!(
            first.environment_path_identity(),
            second.environment_path_identity()
        );
    }

    #[test]
    fn interpreter_executable_path_is_excluded_from_shared_identity() {
        let first = default_plan();
        let second = plan(
            "workspace/.venv",
            Some("3.12"),
            PythonBackend::Auto,
            runtime(
                PythonBackend::Pip,
                "3.12.8",
                "cpython-312",
                "linux",
                "x86_64",
                "/different/python/install/bin/python3",
            ),
            &["default"],
            package_plan(&["pytest"]),
        );

        assert_eq!(first.identity(), second.identity());
        assert_eq!(first.state(), second.state());
        assert_ne!(
            first.resolved_runtime().interpreter_executable(),
            second.resolved_runtime().interpreter_executable()
        );
    }

    #[test]
    fn optional_python_version_is_trimmed_and_empty_is_absent() {
        let pinned_runtime = runtime(
            PythonBackend::Pip,
            "3.13.2",
            "cpython-313",
            "linux",
            "x86_64",
            "/usr/bin/python3",
        );
        let pinned = PythonEnvironmentRequest::new(
            PythonEnvironmentScope::Mirror,
            ".venv",
            Some(" 3.13.2 ".to_owned()),
            PythonBackend::Pip,
            pinned_runtime.clone(),
            Vec::<String>::new(),
            DependencyPlan::default(),
        );
        let unpinned = PythonEnvironmentRequest::new(
            PythonEnvironmentScope::Mirror,
            ".venv",
            Some("  ".to_owned()),
            PythonBackend::Pip,
            pinned_runtime,
            Vec::<String>::new(),
            DependencyPlan::default(),
        );

        assert_eq!(pinned.python_version(), Some("3.13.2"));
        assert_eq!(unpinned.python_version(), None);
    }

    #[test]
    fn profiles_are_deduplicated_sorted_and_part_of_identity() {
        let first = plan(
            "workspace/.venv",
            Some("3.12"),
            PythonBackend::Auto,
            runtime(
                PythonBackend::Pip,
                "3.12.8",
                "cpython-312",
                "linux",
                "x86_64",
                "/usr/bin/python3",
            ),
            &["docs", "dev", "docs", " "],
            DependencyPlan::default(),
        );
        let reordered = plan(
            "workspace/.venv",
            Some("3.12"),
            PythonBackend::Auto,
            runtime(
                PythonBackend::Pip,
                "3.12.8",
                "cpython-312",
                "linux",
                "x86_64",
                "/usr/bin/python3",
            ),
            &["dev", "docs"],
            DependencyPlan::default(),
        );
        let changed = plan(
            "workspace/.venv",
            Some("3.12"),
            PythonBackend::Auto,
            runtime(
                PythonBackend::Pip,
                "3.12.8",
                "cpython-312",
                "linux",
                "x86_64",
                "/usr/bin/python3",
            ),
            &["dev"],
            DependencyPlan::default(),
        );

        assert_eq!(first.selected_profiles(), ["dev", "docs"]);
        assert_eq!(first.identity(), reordered.identity());
        assert_ne!(
            first.identity().fingerprint(),
            changed.identity().fingerprint()
        );
    }

    #[test]
    fn effective_backend_changes_identity_but_policy_does_not() {
        let automatic = default_plan();
        let explicit_pip = plan(
            "workspace/.venv",
            Some("3.12"),
            PythonBackend::Pip,
            runtime(
                PythonBackend::Pip,
                "3.12.8",
                "cpython-312",
                "linux",
                "x86_64",
                "/usr/bin/python3",
            ),
            &["default"],
            package_plan(&["pytest"]),
        );
        let uv = plan(
            "workspace/.venv",
            Some("3.12"),
            PythonBackend::Uv,
            runtime(
                PythonBackend::Uv,
                "3.12.8",
                "cpython-312",
                "linux",
                "x86_64",
                "/usr/bin/python3",
            ),
            &["default"],
            package_plan(&["pytest"]),
        );

        assert_eq!(automatic.requested_backend(), PythonBackend::Auto);
        assert_eq!(automatic.identity(), explicit_pip.identity());
        assert_ne!(
            automatic.identity().fingerprint(),
            uv.identity().fingerprint()
        );
    }

    #[test]
    fn requested_and_actual_versions_change_identity() {
        let base = default_plan();
        let requested_changed = plan(
            "workspace/.venv",
            Some("3.13"),
            PythonBackend::Auto,
            runtime(
                PythonBackend::Pip,
                "3.12.8",
                "cpython-312",
                "linux",
                "x86_64",
                "/usr/bin/python3",
            ),
            &["default"],
            package_plan(&["pytest"]),
        );
        let actual_changed = plan(
            "workspace/.venv",
            Some("3.12"),
            PythonBackend::Auto,
            runtime(
                PythonBackend::Pip,
                "3.12.9",
                "cpython-312",
                "linux",
                "x86_64",
                "/usr/bin/python3",
            ),
            &["default"],
            package_plan(&["pytest"]),
        );

        assert_ne!(
            base.identity().fingerprint(),
            requested_changed.identity().fingerprint()
        );
        assert_ne!(
            base.identity().fingerprint(),
            actual_changed.identity().fingerprint()
        );
    }

    #[test]
    fn implementation_os_and_architecture_change_identity() {
        let base = default_plan();
        let variants = [
            ("pypy-312", "linux", "x86_64"),
            ("cpython-312", "macos", "x86_64"),
            ("cpython-312", "linux", "aarch64"),
        ];

        for (implementation, os, architecture) in variants {
            let changed = plan(
                "workspace/.venv",
                Some("3.12"),
                PythonBackend::Auto,
                runtime(
                    PythonBackend::Pip,
                    "3.12.8",
                    implementation,
                    os,
                    architecture,
                    "/usr/bin/python3",
                ),
                &["default"],
                package_plan(&["pytest"]),
            );
            assert_ne!(
                base.identity().fingerprint(),
                changed.identity().fingerprint()
            );
        }
    }

    #[test]
    fn state_round_trips_all_non_path_identity_without_secrets() {
        let dependency_path = "/home/alice/private/requirements/secret.txt";
        let environment_path = "/home/alice/private/workspace/.venv";
        let interpreter_path = "/home/alice/private/python/bin/python3";
        let plan = PythonEnvironmentRequest::new(
            PythonEnvironmentScope::Repository,
            environment_path,
            Some("3.12".to_owned()),
            PythonBackend::Auto,
            runtime(
                PythonBackend::Uv,
                "3.12.8",
                "CPython-312",
                "Linux",
                "AArch64",
                interpreter_path,
            ),
            ["docs", "dev"],
            DependencyPlan::new([
                NormalizedRequirement::package("private-package[extra]==1.2"),
                NormalizedRequirement::requirements_file(dependency_path, "0123456789abcdef"),
            ]),
        )
        .plan()
        .with_profile_override(Some("dev,docs".to_string()));
        let state = plan.state();

        let serialized = state.to_yaml().expect("state should serialize");
        assert!(!serialized.contains(environment_path));
        assert!(!serialized.contains(interpreter_path));
        assert!(!serialized.contains(dependency_path));
        assert!(!serialized.contains("private-package"));
        assert!(serialized.contains("cpython-312"));
        assert!(serialized.contains("linux"));
        assert!(serialized.contains("aarch64"));
        assert!(serialized.contains("3.12.8"));
        assert!(serialized.contains("uv"));
        assert!(serialized.contains("dev"));
        assert!(serialized.contains("docs"));
        assert!(serialized.contains("dev,docs"));

        let restored = PythonEnvironmentState::from_yaml(&serialized)
            .expect("serialized state should deserialize");
        assert_eq!(restored, state);
        assert!(restored.is_current());
        assert_eq!(restored.profile_override(), Some("dev,docs"));
        assert!(plan.matches_state(&restored));
    }

    #[test]
    fn state_rejects_identity_changes() {
        let first = default_plan();
        let second = plan(
            "workspace/.venv",
            Some("3.13"),
            PythonBackend::Auto,
            runtime(
                PythonBackend::Pip,
                "3.12.8",
                "cpython-312",
                "linux",
                "x86_64",
                "/opt/python/3.12/bin/python3",
            ),
            &["default"],
            package_plan(&["pytest"]),
        );

        assert!(!second.matches_state(&first.state()));
    }
}
