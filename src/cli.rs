use crate as fluxc;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::env;
use std::fs;
use std::hash::{Hash, Hasher};
use std::io::{self, IsTerminal, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use fluxc::{Diagnostic, DiagnosticSource, TerminalRenderOptions};

const FLUX_GDB_SUPPORT: &str = include_str!("../tools/flux-gdb.py");
const COVERAGE_COMPILATION_DIR: &str = "/__flux_coverage__";
const NATIVE_CACHE_RETAINED_ARTIFACTS: usize = 32;
const NATIVE_CACHE_PRUNE_GRACE: Duration = Duration::from_secs(300);

#[derive(Debug)]
enum CliError {
    Message(String),
    Reported,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BuildMode {
    Debug,
    Profile,
    Release,
}

impl BuildMode {
    fn parse(value: &str) -> Result<Self, String> {
        match value {
            "debug" => Ok(Self::Debug),
            "profile" => Ok(Self::Profile),
            "release" => Ok(Self::Release),
            _ => Err(format!(
                "unknown build mode '{value}'; expected debug, profile, or release"
            )),
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Debug => "debug",
            Self::Profile => "profile",
            Self::Release => "release",
        }
    }

    fn clang_args(self) -> &'static [&'static str] {
        match self {
            Self::Debug => &[
                "-O0",
                "-g3",
                "-fno-omit-frame-pointer",
                "-DFLUX_DEBUG_METADATA=1",
            ],
            Self::Profile => &["-O2", "-g", "-fno-omit-frame-pointer", "-DNDEBUG"],
            Self::Release => &["-O3", "-flto", "-DNDEBUG"],
        }
    }

    fn clang_link_args(self) -> &'static [&'static str] {
        match self {
            Self::Debug => &["-g3"],
            Self::Profile => &["-O2", "-g"],
            Self::Release => &["-O3", "-flto"],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NativeInstrumentation {
    None,
    Gprof,
    Coverage,
    AddressSanitizer,
    Timeline,
}

impl NativeInstrumentation {
    const fn cache_tag(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Gprof => "gprof",
            Self::Coverage => "coverage-v2",
            Self::AddressSanitizer => "asan-v1",
            Self::Timeline => "timeline-v1",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct NativeTargetOptions {
    triple: Option<String>,
    sysroot: Option<PathBuf>,
}

impl NativeTargetOptions {
    fn codegen_target(&self) -> fluxc::codegen::NativeTarget {
        match self.triple.as_deref() {
            Some(triple) if triple.contains("windows") => fluxc::codegen::NativeTarget::Windows,
            Some(_) => fluxc::codegen::NativeTarget::Linux,
            None if cfg!(target_os = "windows") => fluxc::codegen::NativeTarget::Windows,
            None => fluxc::codegen::NativeTarget::Linux,
        }
    }
}

#[derive(Debug)]
struct BuildOptions {
    output: Option<PathBuf>,
    reproducibility: Option<PathBuf>,
    mode: BuildMode,
    native_target: NativeTargetOptions,
    locked: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PackageFormat {
    Directory,
    TarGz,
    Container,
    Systemd,
    Static,
    Msix,
}

impl PackageFormat {
    fn parse(value: &str) -> Result<Self, String> {
        match value {
            "directory" | "dir" => Ok(Self::Directory),
            "tar.gz" | "tgz" => Ok(Self::TarGz),
            "container" => Ok(Self::Container),
            "systemd" => Ok(Self::Systemd),
            "static" => Ok(Self::Static),
            "msix" => Ok(Self::Msix),
            _ => Err(format!(
                "unknown package format '{value}'; expected directory, tar.gz, container, systemd, static, or msix"
            )),
        }
    }
}

#[derive(Debug)]
struct PackageOptions {
    output: Option<PathBuf>,
    mode: BuildMode,
    format: PackageFormat,
    native_target: NativeTargetOptions,
    msix_certificate: Option<PathBuf>,
    msix_publisher: Option<String>,
    locked: bool,
}

#[derive(Debug, PartialEq, Eq)]
struct DebugOptions {
    target: PathBuf,
    breakpoints: Vec<String>,
    run_immediately: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProfileKind {
    Cpu,
    Allocation,
    Leaks,
    Sampling,
    Timeline,
    UiInspector,
    PerformanceOverlay,
}

#[derive(Debug, PartialEq, Eq)]
struct ProfileOptions {
    target: PathBuf,
    kind: ProfileKind,
}

#[derive(Debug, PartialEq, Eq)]
struct SymbolizeOptions {
    binary: PathBuf,
    addresses: Vec<String>,
}

#[derive(Debug, PartialEq, Eq)]
struct SplitSymbolsOptions {
    binary: PathBuf,
    output_directory: Option<PathBuf>,
}

#[derive(Debug, PartialEq, Eq)]
struct ObfuscateSymbolsOptions {
    binary: PathBuf,
    output: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AnalysisOptions {
    json: bool,
    locked: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TestOptions {
    mode: BuildMode,
    coverage: bool,
    deterministic_time: bool,
    ui: bool,
    accessibility: bool,
    locked: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AndroidAbi {
    Arm64V8a,
    X86_64,
    ArmeabiV7a,
}

impl AndroidAbi {
    fn parse(value: &str) -> Result<Self, String> {
        match value {
            "arm64-v8a" => Ok(Self::Arm64V8a),
            "x86_64" => Ok(Self::X86_64),
            "armeabi-v7a" => Ok(Self::ArmeabiV7a),
            _ => Err(format!(
                "unknown Android ABI '{value}'; expected arm64-v8a, x86_64, or armeabi-v7a"
            )),
        }
    }

    const fn name(self) -> &'static str {
        match self {
            Self::Arm64V8a => "arm64-v8a",
            Self::X86_64 => "x86_64",
            Self::ArmeabiV7a => "armeabi-v7a",
        }
    }

    fn clang_name(self, api: u32) -> String {
        match self {
            Self::Arm64V8a => format!("aarch64-linux-android{api}-clang"),
            Self::X86_64 => format!("x86_64-linux-android{api}-clang"),
            Self::ArmeabiV7a => format!("armv7a-linux-androideabi{api}-clang"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AndroidArtifactKind {
    Apk,
    Aab,
}

impl AndroidArtifactKind {
    fn parse(value: &str) -> Result<Self, String> {
        match value {
            "apk" => Ok(Self::Apk),
            "aab" => Ok(Self::Aab),
            _ => Err(format!(
                "unknown Android artifact format '{value}'; expected apk or aab"
            )),
        }
    }

    const fn extension(self) -> &'static str {
        match self {
            Self::Apk => "apk",
            Self::Aab => "aab",
        }
    }
}

#[derive(Debug)]
struct AndroidBuildOptions {
    target: PathBuf,
    output: Option<PathBuf>,
    mode: BuildMode,
    abi: AndroidAbi,
    abi_explicit: bool,
    device: Option<String>,
    kind: AndroidArtifactKind,
}

#[derive(Debug)]
struct AndroidPublishOptions {
    target: PathBuf,
    output: Option<PathBuf>,
    json: bool,
}

#[derive(Debug, PartialEq, Eq)]
struct WindowsPublishOptions {
    target: PathBuf,
    output: Option<PathBuf>,
    native_target: String,
    certificate: PathBuf,
    publisher: String,
    json: bool,
}

#[derive(Debug, PartialEq, Eq)]
struct RegistryPublishOptions {
    target: PathBuf,
    repository: Option<String>,
    registry_repository: Option<String>,
}

impl From<String> for CliError {
    fn from(message: String) -> Self {
        Self::Message(message)
    }
}

pub fn main_entry() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(CliError::Message(message)) => {
            eprintln!("{}: {message}", command_name());
            ExitCode::FAILURE
        }
        Err(CliError::Reported) => ExitCode::FAILURE,
    }
}

fn command_name() -> String {
    env::args()
        .next()
        .and_then(|value| PathBuf::from(value).file_name().map(|name| name.to_owned()))
        .and_then(|name| name.to_str().map(str::to_string))
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "flux".to_string())
}

fn parse_add_dependency(args: &[String]) -> Result<fluxc::project::PackageDependency, CliError> {
    if args.len() == 1 && !args[0].starts_with("--") {
        return Ok(fluxc::project::PackageDependency::Registry {
            requirement: args[0].clone(),
        });
    }
    if args.len() == 2 && args[0] == "--path" {
        return Ok(fluxc::project::PackageDependency::Path {
            path: PathBuf::from(&args[1]),
            requirement: None,
        });
    }
    if args.len() == 4 && args[0] == "--path" && args[2] == "--version" {
        return Ok(fluxc::project::PackageDependency::Path {
            path: PathBuf::from(&args[1]),
            requirement: Some(args[3].clone()),
        });
    }
    if args.len() == 4 && args[0] == "--git" && args[2] == "--rev" {
        return Ok(fluxc::project::PackageDependency::Git {
            url: args[1].clone(),
            rev: args[3].clone(),
        });
    }
    Err(CliError::Message(
        "add dependency source must be a SemVer requirement, '--path <relative-path> [--version <requirement>]', or '--git <url> --rev <revision>'"
            .to_string(),
    ))
}

fn run() -> Result<(), CliError> {
    let args = env::args().skip(1).collect::<Vec<_>>();
    if args.is_empty() {
        return Err(CliError::Message(usage()));
    }

    match args[0].as_str() {
        "registry" => {
            if args.get(1).map(String::as_str) != Some("validate") || args.len() != 3 {
                return Err(CliError::Message(
                    "registry syntax is 'registry validate <index-directory>'".to_string(),
                ));
            }
            let path = Path::new(&args[2]);
            fluxc::package_ecosystem::validate_registry_index(path)
                .map_err(|error| CliError::Message(error.to_string()))?;
            println!("valid registry index: {}", path.display());
            Ok(())
        }
        "new" => {
            let path = require_target(&args)?;
            if args.len() != 2 {
                return Err(CliError::Message(
                    "new syntax is 'new <directory>'".to_string(),
                ));
            }
            create_project(path)?;
            println!("created: {}", path.display());
            Ok(())
        }
        "add" => {
            if args.len() < 4 {
                return Err(CliError::Message(
                    "add syntax is 'add <package-dir|flux.toml> <dependency> <requirement> | --path <relative-path> [--version <requirement>] | --git <url> --rev <revision>'"
                        .to_string(),
                ));
            }
            let path = Path::new(&args[1]);
            let name = &args[2];
            let dependency = parse_add_dependency(&args[3..])?;
            match fluxc::project::add_dependency(path, name, dependency) {
                Ok(lock_path) => {
                    println!("added: {name}");
                    println!("locked: {}", lock_path.display());
                    Ok(())
                }
                Err(diagnostics) => Err(CliError::Message(
                    diagnostics
                        .into_iter()
                        .map(|diagnostic| diagnostic.message)
                        .collect::<Vec<_>>()
                        .join("\n"),
                )),
            }
        }
        "remove" => {
            if args.len() != 3 {
                return Err(CliError::Message(
                    "remove syntax is 'remove <package-dir|flux.toml> <dependency>'".to_string(),
                ));
            }
            let path = Path::new(&args[1]);
            let name = &args[2];
            match fluxc::project::remove_dependency(path, name) {
                Ok(lock_path) => {
                    println!("removed: {name}");
                    if let Some(lock_path) = lock_path {
                        println!("locked: {}", lock_path.display());
                    }
                    Ok(())
                }
                Err(diagnostics) => Err(CliError::Message(
                    diagnostics
                        .into_iter()
                        .map(|diagnostic| diagnostic.message)
                        .collect::<Vec<_>>()
                        .join("\n"),
                )),
            }
        }
        "fetch" => {
            if args.len() < 2 || args.len() > 3 || (args.len() == 3 && args[2] != "--offline") {
                return Err(CliError::Message(
                    "fetch syntax is 'fetch <package-dir|flux.toml> [--offline]'".to_string(),
                ));
            }
            let target = Path::new(&args[1]);
            let offline = args.get(2).is_some_and(|value| value == "--offline");
            fluxc::project::ensure_lockfile(target, offline).map_err(|diagnostics| {
                CliError::Message(
                    diagnostics
                        .into_iter()
                        .map(|diagnostic| diagnostic.message)
                        .collect::<Vec<_>>()
                        .join("\n"),
                )
            })?;
            let releases = match fluxc::package_ecosystem::configured_registry_provider(offline) {
                Ok(provider) => fluxc::package_ecosystem::fetch_package_dependencies(
                    target,
                    &provider,
                    offline,
                )
                .map(|graph| graph.releases),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    fluxc::package_ecosystem::fetch_locked_registry_dependencies(target, offline)
                }
                Err(error) => Err(error),
            }
            .map_err(|error| CliError::Message(error.to_string()))?;
            let git_releases =
                fluxc::package_ecosystem::fetch_locked_git_dependencies(target, offline)
                    .map_err(|error| CliError::Message(error.to_string()))?;
            if releases.is_empty() && git_releases.is_empty() {
                match fluxc::project::fetch_dependencies(target) {
                    Ok(0) => println!("fetched: no remote dependencies"),
                    Ok(count) => println!("fetched: {count} local path dependencies"),
                    Err(diagnostics) => {
                        return Err(CliError::Message(
                            diagnostics
                                .into_iter()
                                .map(|diagnostic| diagnostic.message)
                                .collect::<Vec<_>>()
                                .join("\n"),
                        ));
                    }
                }
            } else {
                for release in releases.values() {
                    println!(
                        "fetched: {} {} sha256:{}",
                        release.package, release.version, release.sha256
                    );
                }
                for release in git_releases.values() {
                    println!(
                        "fetched: {} git:{} sha256:{}",
                        release.package, release.commit, release.sha256
                    );
                }
            }
            Ok(())
        }
        "update" => {
            if args.len() != 2 {
                return Err(CliError::Message(
                    "update syntax is 'update <package-dir|flux.toml>'".to_string(),
                ));
            }
            let target = Path::new(&args[1]);
            let lock_path = fluxc::package_ecosystem::update_package_dependencies(target)
                .map_err(|error| CliError::Message(error.to_string()))?;
            println!("updated: {}", lock_path.display());
            Ok(())
        }
        "outdated" => {
            if args.len() != 2 {
                return Err(CliError::Message(
                    "outdated syntax is 'outdated <package-dir|flux.toml>'".to_string(),
                ));
            }
            let target = Path::new(&args[1]);
            fluxc::project::ensure_lockfile(target, true).map_err(|diagnostics| {
                CliError::Message(
                    diagnostics
                        .into_iter()
                        .map(|diagnostic| diagnostic.message)
                        .collect::<Vec<_>>()
                        .join("\n"),
                )
            })?;
            let local_report = fluxc::project::outdated_dependencies(target).map_err(|diagnostics| {
                CliError::Message(
                    diagnostics
                        .into_iter()
                        .map(|diagnostic| diagnostic.message)
                        .collect::<Vec<_>>()
                        .join("\n"),
                )
            })?;
            let local_lines = local_report
                .lines()
                .filter(|line| line.contains("[path:"))
                .collect::<Vec<_>>();
            match fluxc::package_ecosystem::outdated_package_dependencies(target) {
                Ok(outdated) => {
                    if local_lines.is_empty() && outdated.is_empty() {
                        println!("outdated: none");
                    } else {
                        for line in local_lines {
                            println!("{line}");
                        }
                        for dependency in outdated {
                            println!(
                                "outdated: {} {} {} -> {}",
                                dependency.package,
                                dependency.source,
                                dependency.current,
                                dependency.latest
                            );
                        }
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    println!("{local_report}");
                }
                Err(error) => return Err(CliError::Message(error.to_string())),
            }
            Ok(())
        }
        "vendor" => {
            if args.len() < 2 {
                return Err(CliError::Message(
                    "vendor syntax is 'vendor <package-dir|flux.toml> [-o directory] [--offline]'"
                        .to_string(),
                ));
            }
            let target = Path::new(&args[1]);
            let mut offline = false;
            let mut output = None;
            let mut index = 2;
            while index < args.len() {
                match args[index].as_str() {
                    "--offline" => {
                        if offline {
                            return Err(CliError::Message(
                                "vendor accepts --offline only once".to_string(),
                            ));
                        }
                        offline = true;
                        index += 1;
                    }
                    "-o" => {
                        if output.is_some() || index + 1 >= args.len() {
                            return Err(CliError::Message(
                                "vendor syntax is 'vendor <package-dir|flux.toml> [-o directory] [--offline]'"
                                    .to_string(),
                            ));
                        }
                        output = Some(PathBuf::from(&args[index + 1]));
                        index += 2;
                    }
                    _ => {
                        return Err(CliError::Message(
                            "vendor syntax is 'vendor <package-dir|flux.toml> [-o directory] [--offline]'"
                                .to_string(),
                        ));
                    }
                }
            }
            let package_root = if target.is_dir() {
                target.to_path_buf()
            } else {
                target
                    .parent()
                    .unwrap_or_else(|| Path::new("."))
                    .to_path_buf()
            };
            let destination = output.unwrap_or_else(|| package_root.join("vendor"));
            fluxc::project::ensure_lockfile(target, offline).map_err(|diagnostics| {
                CliError::Message(
                    diagnostics
                        .into_iter()
                        .map(|diagnostic| diagnostic.message)
                        .collect::<Vec<_>>()
                        .join("\n"),
                )
            })?;
            let vendored = fluxc::package_ecosystem::vendor_locked_package_dependencies(
                target,
                &destination,
                offline,
            )
            .map_err(|error| CliError::Message(error.to_string()))?;
            println!("vendored: {}", destination.display());
            println!("packages: {}", vendored.registry.len() + vendored.git.len());
            Ok(())
        }
        "lock" => {
            let path = require_target(&args)?;
            if args.len() != 2 {
                return Err(CliError::Message(
                    "lock syntax is 'lock <package-dir|flux.toml>'".to_string(),
                ));
            }
            match fluxc::project::write_lockfile(path) {
                Ok(lock_path) => {
                    println!("locked: {}", lock_path.display());
                    Ok(())
                }
                Err(diagnostics) => Err(CliError::Message(
                    diagnostics
                        .into_iter()
                        .map(|diagnostic| diagnostic.message)
                        .collect::<Vec<_>>()
                        .join("\n"),
                )),
            }
        }
        "tree" => {
            let path = require_target(&args)?;
            if args.len() != 2 {
                return Err(CliError::Message(
                    "tree syntax is 'tree <package-dir|flux.toml>'".to_string(),
                ));
            }
            match fluxc::project::dependency_tree(path) {
                Ok(tree) => {
                    println!("{tree}");
                    Ok(())
                }
                Err(diagnostics) => Err(CliError::Message(
                    diagnostics
                        .into_iter()
                        .map(|diagnostic| diagnostic.message)
                        .collect::<Vec<_>>()
                        .join("\n"),
                )),
            }
        }
        "why" => {
            let path = require_target(&args)?;
            if args.len() != 3 {
                return Err(CliError::Message(
                    "why syntax is 'why <package-dir|flux.toml> <dependency>'".to_string(),
                ));
            }
            match fluxc::project::dependency_why(path, &args[2]) {
                Ok(paths) => {
                    println!("{paths}");
                    Ok(())
                }
                Err(diagnostics) => Err(CliError::Message(
                    diagnostics
                        .into_iter()
                        .map(|diagnostic| diagnostic.message)
                        .collect::<Vec<_>>()
                        .join("\n"),
                )),
            }
        }
        "check" | "analyze" => {
            let path = require_target(&args)?;
            let options = analysis_options(&args[0], &args[2..])?;
            let resolved =
                fluxc::project::resolve_entry(path).unwrap_or_else(|_| path.to_path_buf());
            let source_id = fluxc::SourceId::from_name(resolved.to_string_lossy().as_ref());
            let (diagnostics, sources) = match fluxc::project::ensure_lockfile(path, options.locked)
            {
                Ok(_) => check_workspace_with_sources(path),
                Err(diagnostics) => (diagnostics, Vec::new()),
            };
            if diagnostics.is_empty() {
                if options.json {
                    println!(
                        "{}",
                        fluxc::diagnostics_envelope_to_json(true, source_id, &[])
                    );
                } else {
                    println!("ok: {}", path.display());
                }
                return Ok(());
            }
            if options.json {
                println!(
                    "{}",
                    fluxc::diagnostics_envelope_to_json(false, source_id, &diagnostics)
                );
            } else {
                report_diagnostics(path, &diagnostics, &sources);
            }
            Err(CliError::Reported)
        }
        "grammar" => {
            if args.len() == 2 && args[1] == "--version" {
                println!("{}", fluxc::GRAMMAR_VERSION);
                return Ok(());
            }
            Err(CliError::Message(
                "grammar syntax is 'grammar --version'".to_string(),
            ))
        }
        "ui" => {
            if args.len() == 2 && args[1] == "--version" {
                println!("{}", fluxc::UI_API_VERSION);
                return Ok(());
            }
            Err(CliError::Message("ui syntax is 'ui --version'".to_string()))
        }
        "abi" => {
            if args.len() == 2 && args[1] == "--version" {
                println!("{}", fluxc::NATIVE_ABI_POLICY_VERSION);
                return Ok(());
            }
            Err(CliError::Message(
                "abi syntax is 'abi --version'".to_string(),
            ))
        }
        "memory" => {
            if args.len() == 2 && args[1] == "--version" {
                println!("{}", fluxc::TYPE_MEMORY_MODEL_VERSION);
                return Ok(());
            }
            Err(CliError::Message(
                "memory syntax is 'memory --version'".to_string(),
            ))
        }
        "platforms" => {
            if args.len() == 2 && args[1] == "--version" {
                println!("{}", fluxc::PLATFORM_SUPPORT_POLICY_VERSION);
                return Ok(());
            }
            if args.len() == 2 && args[1] == "--json" {
                println!("{}", fluxc::platform_support_json());
                return Ok(());
            }
            Err(CliError::Message(
                "platforms syntax is 'platforms --version' or 'platforms --json'".to_string(),
            ))
        }
        "format" => {
            if args.len() == 2 && args[1] == "--version" {
                println!("{}", fluxc::formatter::FORMATTER_VERSION);
                return Ok(());
            }
            let path = require_source(&args)?;
            let check_only = match &args[2..] {
                [] => false,
                [flag] if flag == "--check" => true,
                _ => {
                    return Err(CliError::Message(
                        "format syntax is 'format <file.flux> [--check]' or 'format --version'"
                            .to_string(),
                    ));
                }
            };
            let source = fs::read_to_string(path)
                .map_err(|error| format!("failed to read '{}': {error}", path.display()))?;
            let formatted = match fluxc::formatter::format_source(&source) {
                Ok(formatted) => formatted,
                Err(diagnostics) => {
                    let source_id = canonical_source_id(path);
                    let source_context = DiagnosticSource::new(
                        source_id,
                        path.display().to_string(),
                        source.clone(),
                    );
                    report_diagnostic_context(&diagnostics, &[source_context]);
                    return Err(CliError::Reported);
                }
            };
            if formatted == source {
                if check_only {
                    println!("formatted: {}", path.display());
                }
                return Ok(());
            }
            if check_only {
                return Err(CliError::Message(format!(
                    "{} is not canonically formatted",
                    path.display()
                )));
            }
            fs::write(path, formatted)
                .map_err(|error| format!("failed to write '{}': {error}", path.display()))?;
            println!("formatted: {}", path.display());
            Ok(())
        }
        "emit-c" => {
            let path = require_target(&args)?;
            let sources = validate_project(path)?;
            let generated = match fluxc::project::compile_to_c(path) {
                Ok(generated) => generated,
                Err(diagnostic) => {
                    report_diagnostics(path, &[diagnostic], &sources);
                    return Err(CliError::Reported);
                }
            };
            if let Some(output) = output_path(&args[2..])? {
                fs::write(&output, generated)
                    .map_err(|error| format!("failed to write '{}': {error}", output.display()))?;
            } else {
                print!("{generated}");
            }
            Ok(())
        }
        "emit-llvm" => {
            let path = require_target(&args)?;
            let sources = validate_project(path)?;
            let generated = match fluxc::project::compile_to_c(path) {
                Ok(generated) => generated,
                Err(diagnostic) => {
                    report_diagnostics(path, &[diagnostic], &sources);
                    return Err(CliError::Reported);
                }
            };
            let llvm = emit_llvm_from_c(&generated)?;
            if let Some(output) = output_path(&args[2..])? {
                fs::write(&output, llvm)
                    .map_err(|error| format!("failed to write '{}': {error}", output.display()))?;
            } else {
                print!("{llvm}");
            }
            Ok(())
        }
        "emit-c-header" => {
            let path = require_target(&args)?;
            let sources = validate_project(path)?;
            let generated = match fluxc::project::compile_to_c_header(path) {
                Ok(generated) => generated,
                Err(diagnostic) => {
                    report_diagnostics(path, &[diagnostic], &sources);
                    return Err(CliError::Reported);
                }
            };
            if let Some(output) = output_path(&args[2..])? {
                fs::write(&output, generated)
                    .map_err(|error| format!("failed to write '{}': {error}", output.display()))?;
            } else {
                print!("{generated}");
            }
            Ok(())
        }
        "emit-apple-bindings" => {
            let path = require_target(&args)?;
            let manifest_path = if path.is_dir() {
                path.join("flux.toml")
            } else if path.file_name().and_then(|name| name.to_str()) == Some("flux.toml") {
                path.to_path_buf()
            } else {
                return Err(CliError::Message(
                    "Apple bindings require a manifest-backed package directory or flux.toml"
                        .to_string(),
                ));
            };
            let manifest = fluxc::project::read_manifest(&manifest_path).map_err(|diagnostics| {
                diagnostics
                    .into_iter()
                    .map(|diagnostic| diagnostic.to_string())
                    .collect::<Vec<_>>()
                    .join("\n")
            })?;
            let sources = validate_project(&manifest.path)?;
            let header = match fluxc::project::compile_to_c_header(&manifest.path) {
                Ok(header) => header,
                Err(diagnostic) => {
                    report_diagnostics(&manifest.path, &[diagnostic], &sources);
                    return Err(CliError::Reported);
                }
            };
            let module = apple_module_name(&manifest.name);
            let package_root = manifest
                .path
                .parent()
                .expect("canonical manifest has a parent");
            let output = output_path(&args[2..])?.unwrap_or_else(|| {
                package_root
                    .join("dist")
                    .join(format!("{}-apple-bindings", manifest.name))
            });
            if output.exists() {
                return Err(CliError::Message(format!(
                    "Apple binding output '{}' already exists; remove it or choose another path with -o",
                    output.display()
                )));
            }
            fs::create_dir_all(&output).map_err(|error| {
                format!(
                    "failed to create Apple binding output '{}': {error}",
                    output.display()
                )
            })?;
            let header_path = output.join(format!("{module}.h"));
            let module_map_path = output.join("module.modulemap");
            if let Err(error) = fs::write(&header_path, header)
                .and_then(|_| fs::write(&module_map_path, apple_module_map(&module)))
            {
                let _ = fs::remove_dir_all(&output);
                return Err(CliError::Message(format!(
                    "failed to write Apple bindings '{}': {error}",
                    output.display()
                )));
            }
            println!("Apple bindings: {}", output.display());
            Ok(())
        }
        "build" => {
            if args.get(1).is_some_and(|value| value == "web") {
                return build_web_command(&args[2..]);
            }
            if args.get(1).is_some_and(|value| value == "android") {
                return build_android_command(&args[2..], BuildMode::Release, false, true)
                    .map(|_| ());
            }
            let path = require_target(&args)?;
            let options = build_options(&args[2..], BuildMode::Release)?;
            build_workspace_targets(path, options)
        }
        "package" => {
            if args.get(1).is_some_and(|value| value == "web") {
                return package_web_command(&args[2..]);
            }
            let path = require_target(&args)?;
            let options = package_options(&args[2..])?;
            package_target(path, options)
        }
        "publish" => {
            if args.get(1).is_some_and(|value| value == "android") {
                return publish_android_command(&args[2..]);
            }
            if args.get(1).is_some_and(|value| value == "windows") {
                return publish_windows_command(&args[2..]);
            }
            if args.get(1).is_some_and(|value| value == "package") {
                return publish_registry_package_command(&args[2..]);
            }
            Err(CliError::Message(
                "publish syntax is 'publish package <package-dir|flux.toml> [--repo owner/name] [--registry owner/name]', 'publish android <package-dir|flux.toml> [-o artifact.aab] [--json]', or 'publish windows <package-dir|flux.toml> --certificate <publisher.pfx> --publisher <identity> [-o artifact.msix] [--target <triple>] [--json]'"
                    .to_string(),
            ))
        }
        "run" => {
            if args.get(1).is_some_and(|value| value == "web") {
                return run_web_command(&args[2..]);
            }
            if args.get(1).is_some_and(|value| value == "android") {
                let built = build_android_command(&args[2..], BuildMode::Debug, true, true)?;
                return run_android_apk(&built);
            }
            let path = require_target(&args)?;
            let options = build_options(&args[2..], BuildMode::Debug)?;
            if options.output.is_some() {
                return Err(CliError::Message(
                    "run does not accept '-o'; development binaries are managed automatically"
                        .to_string(),
                ));
            }
            if options.native_target != NativeTargetOptions::default() {
                return Err(CliError::Message(
                    "run executes on the development host and does not accept '--target' or '--sysroot'; use 'build' for cross-target artifacts"
                        .to_string(),
                ));
            }
            fluxc::project::ensure_lockfile(path, options.locked).map_err(|diagnostics| {
                diagnostics
                    .into_iter()
                    .map(|diagnostic| diagnostic.message)
                    .collect::<Vec<_>>()
                    .join("\n")
            })?;
            run_development(path, options.mode)
        }
        "test" => {
            let path = require_target(&args)?;
            let options = test_options(&args[2..])?;
            fluxc::project::ensure_lockfile(path, options.locked).map_err(|diagnostics| {
                diagnostics
                    .into_iter()
                    .map(|diagnostic| diagnostic.message)
                    .collect::<Vec<_>>()
                    .join("\n")
            })?;
            run_tests(path, options)
        }
        "debug" => {
            let options = debug_options(&args[1..])?;
            debug_target(&options)
        }
        "profile" => {
            let options = profile_options(&args[1..])?;
            match options.kind {
                ProfileKind::Cpu => profile_cpu_target(&options.target),
                ProfileKind::Allocation => profile_allocation_target(&options.target),
                ProfileKind::Leaks => profile_leak_target(&options.target),
                ProfileKind::Sampling => profile_sampling_target(&options.target),
                ProfileKind::Timeline => profile_timeline_target(&options.target, false),
                ProfileKind::UiInspector => profile_ui_inspector_target(&options.target),
                ProfileKind::PerformanceOverlay => profile_timeline_target(&options.target, true),
            }
        }
        "symbolize" => {
            let options = symbolize_options(&args[1..])?;
            symbolize_binary(&options)
        }
        "symbols" => match args.get(1).map(String::as_str) {
            Some("split") => {
                let options = split_symbols_options(&args[2..])?;
                split_debug_symbols(&options)
            }
            Some("obfuscate") => {
                let options = obfuscate_symbols_options(&args[2..])?;
                obfuscate_native_symbols(&options)
            }
            _ => Err(CliError::Message(
                "symbols syntax is 'symbols split <native-binary> [-o directory]' or 'symbols obfuscate <native-binary> [-o binary]'"
                    .to_string(),
            )),
        },
        "devices" => {
            if args.len() != 1 {
                return Err(CliError::Message("devices syntax is 'devices'".to_string()));
            }
            run_devices()
        }
        "doctor" => {
            if args.len() != 1 {
                return Err(CliError::Message("doctor syntax is 'doctor'".to_string()));
            }
            run_doctor()
        }
        "verify-reproducibility" => {
            if args.len() != 3 {
                return Err(CliError::Message(
                    "verify-reproducibility syntax is 'verify-reproducibility <metadata-a> <metadata-b>'"
                        .to_string(),
                ));
            }
            verify_reproducibility_metadata(Path::new(&args[1]), Path::new(&args[2]))
        }
        "cache" => manage_native_cache(&args[1..]),
        "clean" => {
            let path = require_target(&args)?;
            if args.len() != 2 {
                return Err(CliError::Message(
                    "clean syntax is 'clean <file.flux|package-dir|flux.toml>'".to_string(),
                ));
            }
            clean_target(path)
        }
        "lsp" => {
            if args.len() != 1 {
                return Err(CliError::Message("lsp syntax is 'lsp'".to_string()));
            }
            fluxc::lsp::run_stdio()
                .map_err(|error| CliError::Message(format!("language server failed: {error}")))
        }
        _ => Err(CliError::Message(usage())),
    }
}

#[derive(Debug)]
struct AndroidBuildResult {
    artifact: PathBuf,
    application_id: String,
    activity_name: String,
    kind: AndroidArtifactKind,
    abi: AndroidAbi,
    device: Option<String>,
}

#[derive(Debug)]
struct AndroidSigningConfig {
    keystore: PathBuf,
    key_alias: String,
    store_password: std::ffi::OsString,
    key_password: std::ffi::OsString,
    release: bool,
}

fn validate_android_binding_availability(generated_c: &str, min_sdk: u32) -> Result<(), CliError> {
    if let Some(binding) =
        crate::android_bindings::first_unavailable_reachable_binding(generated_c, min_sdk)
    {
        return Err(CliError::Message(format!(
            "android.{} requires minSdk {}, but this package configures min_sdk = {}",
            binding.name, binding.minimum_sdk, min_sdk
        )));
    }
    Ok(())
}

fn compile_web_html(target: &Path) -> Result<String, CliError> {
    compile_web_html_with_wasm(target, fluxc::web::WasmPolicy::Never)
}

fn compile_web_html_with_wasm(
    target: &Path,
    wasm_policy: fluxc::web::WasmPolicy,
) -> Result<String, CliError> {
    let sources = validate_project(target)?;
    let analysis = match fluxc::project::analyze(target) {
        Ok(analysis) => analysis,
        Err(diagnostics) => {
            report_diagnostics(target, &diagnostics, &sources);
            return Err(CliError::Reported);
        }
    };
    match fluxc::web::emit_html_with_wasm(&analysis.program, wasm_policy) {
        Ok(generated) => Ok(generated),
        Err(diagnostic) => {
            report_diagnostics(target, &[diagnostic], &sources);
            Err(CliError::Reported)
        }
    }
}

fn web_build_options(
    args: &[String],
) -> Result<(Option<PathBuf>, fluxc::web::WasmPolicy), CliError> {
    let mut output = None;
    let mut wasm = fluxc::web::WasmPolicy::Never;
    let mut wasm_seen = false;
    let mut index = 0usize;
    while index < args.len() {
        match args[index].as_str() {
            "-o" => {
                if output.is_some() {
                    return Err(CliError::Message(
                        "output path may only be specified once".to_string(),
                    ));
                }
                let Some(value) = args.get(index + 1) else {
                    return Err(CliError::Message(
                        "'-o' requires an output path".to_string(),
                    ));
                };
                output = Some(PathBuf::from(value));
                index += 2;
            }
            "--wasm" => {
                if wasm_seen {
                    return Err(CliError::Message(
                        "web WASM policy may only be specified once".to_string(),
                    ));
                }
                let Some(value) = args.get(index + 1) else {
                    return Err(CliError::Message(
                        "'--wasm' requires never, auto, or always".to_string(),
                    ));
                };
                wasm = match value.as_str() {
                    "never" => fluxc::web::WasmPolicy::Never,
                    "auto" => fluxc::web::WasmPolicy::Auto,
                    "always" => fluxc::web::WasmPolicy::Always,
                    _ => {
                        return Err(CliError::Message(format!(
                            "unknown web WASM policy '{value}'; expected never, auto, or always"
                        )));
                    }
                };
                wasm_seen = true;
                index += 2;
            }
            other => {
                return Err(CliError::Message(format!(
                    "unknown web build option '{other}'; expected -o or --wasm"
                )));
            }
        }
    }
    Ok((output, wasm))
}

fn package_web_command(args: &[String]) -> Result<(), CliError> {
    let Some(target_value) = args.first() else {
        return Err(CliError::Message(
            "web package syntax is 'package web <file.flux|package-dir|flux.toml> [-o directory] [--wasm never|auto|always]'"
                .to_string(),
        ));
    };
    let target = Path::new(target_value);
    let (output_override, wasm_policy) = web_build_options(&args[1..])?;
    let output = if let Some(output) = output_override {
        output
    } else if target.is_dir()
        || target.file_name().and_then(|name| name.to_str()) == Some("flux.toml")
    {
        let manifest_path = if target.is_dir() {
            target.join("flux.toml")
        } else {
            target.to_path_buf()
        };
        let manifest = fluxc::project::read_manifest(&manifest_path).map_err(|diagnostics| {
            diagnostics
                .into_iter()
                .map(|diagnostic| diagnostic.to_string())
                .collect::<Vec<_>>()
                .join("\n")
        })?;
        let root = manifest
            .path
            .parent()
            .expect("canonical manifest has a parent");
        let version = manifest.version.as_deref().unwrap_or("unversioned");
        root.join("dist")
            .join(format!("{}-{version}-web", manifest.name))
    } else {
        let stem = target
            .file_stem()
            .and_then(|name| name.to_str())
            .filter(|name| !name.is_empty())
            .unwrap_or("flux-app");
        target
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("dist")
            .join(format!("{stem}-web"))
    };
    if output.exists() {
        return Err(CliError::Message(format!(
            "web package output '{}' already exists; remove it or choose another path with -o",
            output.display()
        )));
    }
    let generated = compile_web_html_with_wasm(target, wasm_policy)?;
    fs::create_dir_all(&output)
        .map_err(|error| format!("failed to create '{}': {error}", output.display()))?;
    let index = output.join("index.html");
    if let Err(error) = fs::write(&index, generated) {
        let _ = fs::remove_dir_all(&output);
        return Err(CliError::Message(format!(
            "failed to write '{}': {error}",
            index.display()
        )));
    }
    println!("packaged (web): {}", output.display());
    Ok(())
}

fn build_web_command(args: &[String]) -> Result<(), CliError> {
    let Some(target) = args.first() else {
        return Err(CliError::Message(
            "web build syntax is 'build web <file.flux|package-dir|flux.toml> [-o directory] [--wasm never|auto|always]'"
                .to_string(),
        ));
    };
    let target = Path::new(target);
    let (output_override, wasm_policy) = web_build_options(&args[1..])?;
    let output = output_override.unwrap_or_else(|| {
        if target.is_dir() {
            target.join("build/web")
        } else {
            target
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .join("build/web")
        }
    });
    let generated = compile_web_html_with_wasm(target, wasm_policy)?;
    if output.exists() && !output.is_dir() {
        return Err(CliError::Message(format!(
            "web output '{}' exists and is not a directory",
            output.display()
        )));
    }
    fs::create_dir_all(&output)
        .map_err(|error| format!("failed to create '{}': {error}", output.display()))?;
    let index = output.join("index.html");
    fs::write(&index, generated)
        .map_err(|error| format!("failed to write '{}': {error}", index.display()))?;
    println!("built (web): {}", index.display());
    Ok(())
}

#[derive(Debug)]
struct WebDevState {
    html: String,
    checked_stamp: u64,
    version: u64,
}

fn run_web_command(args: &[String]) -> Result<(), CliError> {
    let Some(target) = args.first() else {
        return Err(CliError::Message(
            "web run syntax is 'run web <file.flux|package-dir|flux.toml> [--host address] [--port number]'"
                .to_string(),
        ));
    };
    let target = PathBuf::from(target);
    let (host, port) = web_dev_options(&args[1..])?;
    let html = compile_web_html(&target)?;
    let checked_stamp = web_source_stamp(&target)?;
    let mut state = WebDevState {
        html,
        checked_stamp,
        version: 1,
    };
    let listener = TcpListener::bind((host.as_str(), port)).map_err(|error| {
        CliError::Message(format!(
            "failed to bind web development server on {host}:{port}: {error}"
        ))
    })?;
    let address = listener.local_addr().map_err(|error| {
        CliError::Message(format!(
            "failed to inspect web development server address: {error}"
        ))
    })?;
    println!("serving (web): http://{address}");
    for connection in listener.incoming() {
        let mut stream = connection.map_err(|error| {
            CliError::Message(format!("web development server accept failed: {error}"))
        })?;
        serve_web_dev_connection(&mut stream, &target, &mut state)?;
    }
    Ok(())
}

fn web_dev_options(args: &[String]) -> Result<(String, u16), CliError> {
    let mut host = "127.0.0.1".to_string();
    let mut port = 4173u16;
    let mut index = 0usize;
    while index < args.len() {
        match args[index].as_str() {
            "--host" => {
                let Some(value) = args.get(index + 1) else {
                    return Err(CliError::Message("--host requires an address".to_string()));
                };
                if value.trim().is_empty() {
                    return Err(CliError::Message(
                        "--host address must not be empty".to_string(),
                    ));
                }
                host = value.clone();
                index += 2;
            }
            "--port" => {
                let Some(value) = args.get(index + 1) else {
                    return Err(CliError::Message("--port requires a number".to_string()));
                };
                port = value.parse::<u16>().map_err(|_| {
                    CliError::Message(format!("invalid web development server port '{value}'"))
                })?;
                index += 2;
            }
            other => {
                return Err(CliError::Message(format!(
                    "unknown web run option '{other}'; expected --host or --port"
                )));
            }
        }
    }
    Ok((host, port))
}

fn web_source_stamp(target: &Path) -> Result<u64, CliError> {
    let root = if target.is_dir() {
        target
    } else {
        target.parent().unwrap_or_else(|| Path::new("."))
    };
    let mut files = Vec::new();
    collect_web_source_files(root, &mut files).map_err(|error| {
        CliError::Message(format!(
            "failed to inspect web source tree '{}': {error}",
            root.display()
        ))
    })?;
    if target.is_file() && !files.iter().any(|path| path == target) {
        files.push(target.to_path_buf());
    }
    files.sort();
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for path in files {
        path.hash(&mut hasher);
        let bytes = fs::read(&path).map_err(|error| {
            CliError::Message(format!(
                "failed to read web source '{}': {error}",
                path.display()
            ))
        })?;
        bytes.hash(&mut hasher);
    }
    Ok(hasher.finish())
}

fn collect_web_source_files(root: &Path, files: &mut Vec<PathBuf>) -> io::Result<()> {
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("");
            if matches!(name, ".git" | "build" | "target") {
                continue;
            }
            collect_web_source_files(&path, files)?;
            continue;
        }
        let is_flux = path.extension().and_then(|extension| extension.to_str()) == Some("flux");
        let is_manifest = path.file_name().and_then(|name| name.to_str()) == Some("flux.toml");
        if is_flux || is_manifest {
            files.push(path);
        }
    }
    Ok(())
}

fn refresh_web_dev_state(target: &Path, state: &mut WebDevState) -> Result<(), CliError> {
    let stamp = web_source_stamp(target)?;
    if stamp == state.checked_stamp {
        return Ok(());
    }
    state.checked_stamp = stamp;
    match compile_web_html(target) {
        Ok(html) => {
            state.html = html;
            state.version = state.version.wrapping_add(1).max(1);
            println!("rebuilt (web): version {}", state.version);
        }
        Err(CliError::Reported) => {}
        Err(error) => return Err(error),
    }
    Ok(())
}

fn web_dev_document(html: &str, version: u64) -> String {
    let script = format!(
        "<script>const fluxDevVersion={version};setInterval(async()=>{{try{{const response=await fetch('/__flux_version',{{cache:'no-store'}});if(!response.ok)return;const next=Number(await response.text());if(next!==fluxDevVersion)location.reload();}}catch(_error){{}}}},350);</script>"
    );
    html.replacen("</body>", &format!("{script}</body>"), 1)
}

fn web_dev_response(
    target: &Path,
    state: &mut WebDevState,
    request_path: &str,
) -> Result<(u16, &'static str, String), CliError> {
    refresh_web_dev_state(target, state)?;
    let path = request_path.split('?').next().unwrap_or(request_path);
    match path {
        "/" | "/index.html" => Ok((
            200,
            "text/html; charset=utf-8",
            web_dev_document(&state.html, state.version),
        )),
        "/__flux_version" => Ok((200, "text/plain; charset=utf-8", state.version.to_string())),
        _ => Ok((404, "text/plain; charset=utf-8", "not found\n".to_string())),
    }
}

fn serve_web_dev_connection(
    stream: &mut TcpStream,
    target: &Path,
    state: &mut WebDevState,
) -> Result<(), CliError> {
    let mut request = [0u8; 8192];
    let read = stream.read(&mut request).map_err(|error| {
        CliError::Message(format!("web development server read failed: {error}"))
    })?;
    let request = String::from_utf8_lossy(&request[..read]);
    let mut parts = request.lines().next().unwrap_or("").split_whitespace();
    let method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("/");
    let (status, content_type, body) = if method == "GET" {
        web_dev_response(target, state, path)?
    } else {
        (
            405,
            "text/plain; charset=utf-8",
            "method not allowed\n".to_string(),
        )
    };
    let reason = match status {
        200 => "OK",
        404 => "Not Found",
        405 => "Method Not Allowed",
        _ => "Error",
    };
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes()).map_err(|error| {
        CliError::Message(format!("web development server write failed: {error}"))
    })?;
    Ok(())
}

fn build_android_command(
    args: &[String],
    default_mode: BuildMode,
    for_run: bool,
    announce: bool,
) -> Result<AndroidBuildResult, CliError> {
    let mut options = android_build_options(args, default_mode)?;
    if !for_run && options.device.is_some() {
        return Err(CliError::Message(
            "'--device' is only valid with 'run android'".to_string(),
        ));
    }
    if for_run && !options.abi_explicit {
        if let Some(detected) = detect_android_run_abi(options.device.as_deref()) {
            options.abi = detected;
        } else if let Some(device) = options.device.as_deref() {
            return Err(CliError::Message(format!(
                "could not determine ABI for requested Android device '{device}'; verify the device is responsive or pass '--abi <abi>' explicitly"
            )));
        }
    }
    if for_run && options.kind != AndroidArtifactKind::Apk {
        return Err(CliError::Message(
            "flux run android requires '--format apk'; AAB files are publishing artifacts and cannot be installed directly"
                .to_string(),
        ));
    }
    let manifest_path = if options.target.is_dir() {
        options.target.join("flux.toml")
    } else if options.target.file_name().and_then(|name| name.to_str()) == Some("flux.toml") {
        options.target.clone()
    } else {
        return Err(CliError::Message(
            "Android builds require a manifest-backed package directory or flux.toml".to_string(),
        ));
    };
    let manifest = fluxc::project::read_manifest(&manifest_path).map_err(|diagnostics| {
        diagnostics
            .into_iter()
            .map(|diagnostic| diagnostic.to_string())
            .collect::<Vec<_>>()
            .join("\n")
    })?;
    let package_root = manifest
        .path
        .parent()
        .expect("canonical manifest has a parent");
    let analysis =
        fluxc::project::analyze_for_target(&manifest.path, fluxc::codegen::NativeTarget::Android)
            .map_err(|diagnostics| {
            diagnostics
                .into_iter()
                .map(|diagnostic| diagnostic.to_string())
                .collect::<Vec<_>>()
                .join("\n")
        })?;
    if analysis.program.application.is_none() {
        return Err(CliError::Message(
            "Android application builds require an 'app' declaration".to_string(),
        ));
    }
    let generated = analysis
        .emit_c_cached_for_target(&manifest.path, fluxc::codegen::NativeTarget::Android)
        .map_err(|diagnostic| diagnostic.to_string())?;
    validate_android_binding_availability(&generated, manifest.android.min_sdk)?;
    let output = options.output.unwrap_or_else(|| {
        let file_name = match options.kind {
            AndroidArtifactKind::Apk => format!(
                "{}-{}.{}",
                manifest.name,
                options.abi.name(),
                options.kind.extension()
            ),
            AndroidArtifactKind::Aab => {
                format!(
                    "{}-{}.{}",
                    manifest.name,
                    options.mode.name(),
                    options.kind.extension()
                )
            }
        };
        package_root
            .join("build")
            .join("android")
            .join(options.mode.name())
            .join(file_name)
    });
    match options.kind {
        AndroidArtifactKind::Apk => {
            build_android_apk(&generated, &manifest, &output, options.mode, options.abi)?
        }
        AndroidArtifactKind::Aab => {
            build_android_aab(&generated, &manifest, &output, options.mode)?
        }
    }
    let target = if options.kind == AndroidArtifactKind::Apk {
        options.abi.name()
    } else {
        "all ABIs"
    };
    if announce {
        println!(
            "built Android {} {} {}: {}",
            options.kind.extension().to_uppercase(),
            target,
            options.mode.name(),
            output.display()
        );
    }
    Ok(AndroidBuildResult {
        artifact: output,
        application_id: manifest.android.application_id,
        activity_name: if android_has_generated_activity(&generated) {
            "app.flux.runtime.FluxActivity".to_string()
        } else {
            "android.app.NativeActivity".to_string()
        },
        kind: options.kind,
        abi: options.abi,
        device: options.device,
    })
}

fn registry_publish_options(args: &[String]) -> Result<RegistryPublishOptions, String> {
    let Some(target) = args.first() else {
        return Err(
            "package publish syntax is 'publish package <package-dir|flux.toml> [--repo owner/name] [--registry owner/name]'"
                .to_string(),
        );
    };
    if target.starts_with("--") {
        return Err("package publish requires a package directory or flux.toml target".to_string());
    }
    let mut repository = None;
    let mut registry_repository = None;
    let mut index = 1usize;
    while index < args.len() {
        let (slot, label) = match args[index].as_str() {
            "--repo" => (&mut repository, "--repo"),
            "--registry" => (&mut registry_repository, "--registry"),
            option => return Err(format!("unknown package publish option '{option}'")),
        };
        if slot.is_some() || index + 1 >= args.len() {
            return Err(format!(
                "package publish {label} must be specified exactly once with owner/name"
            ));
        }
        *slot = Some(args[index + 1].clone());
        index += 2;
    }
    Ok(RegistryPublishOptions {
        target: PathBuf::from(target),
        repository,
        registry_repository,
    })
}

fn github_repository_parts(repository: &str) -> Result<(&str, &str), String> {
    let mut parts = repository.split('/');
    let owner = parts.next().unwrap_or_default();
    let name = parts.next().unwrap_or_default();
    if owner.is_empty()
        || name.is_empty()
        || name.ends_with(".git")
        || parts.next().is_some()
        || !owner
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
    {
        return Err(format!(
            "GitHub repository '{repository}' must use canonical owner/name syntax"
        ));
    }
    Ok((owner, name))
}

fn github_cli() -> std::ffi::OsString {
    env::var_os("FLUX_GITHUB_CLI").unwrap_or_else(|| "gh".into())
}

fn github_raw(args: &[String], cwd: Option<&Path>) -> io::Result<std::process::Output> {
    let mut command = Command::new(github_cli());
    command.args(args);
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    command.output()
}

fn command_output_text(
    program: &str,
    args: &[String],
    cwd: Option<&Path>,
) -> Result<String, CliError> {
    let output = if program == "gh" {
        github_raw(args, cwd)
    } else {
        let mut command = Command::new(program);
        command.args(args);
        if let Some(cwd) = cwd {
            command.current_dir(cwd);
        }
        command.output()
    }
    .map_err(|error| CliError::Message(format!("failed to run {program}: {error}")))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(CliError::Message(if stderr.is_empty() {
            format!("{program} command failed")
        } else {
            stderr
        }));
    }
    String::from_utf8(output.stdout)
        .map(|value| value.trim().to_string())
        .map_err(|_| CliError::Message(format!("{program} output was not UTF-8")))
}

fn package_root_for_publish(target: &Path) -> Result<PathBuf, CliError> {
    let manifest = if target.is_dir() {
        target.join("flux.toml")
    } else if target.file_name().and_then(|name| name.to_str()) == Some("flux.toml") {
        target.to_path_buf()
    } else {
        return Err(CliError::Message(
            "package publishing requires a manifest-backed package directory or flux.toml"
                .to_string(),
        ));
    };
    let manifest = fs::canonicalize(&manifest).map_err(|error| {
        CliError::Message(format!(
            "failed to resolve package manifest '{}': {error}",
            manifest.display()
        ))
    })?;
    Ok(manifest
        .parent()
        .expect("canonical package manifest has a parent")
        .to_path_buf())
}

fn ensure_github_release(
    repository: &str,
    prepared: &fluxc::package_ecosystem::PreparedRegistryPublish,
    work: &Path,
) -> Result<(), CliError> {
    let tag = format!("v{}", prepared.release.version);
    let title = format!("{} {}", prepared.release.package, prepared.release.version);
    let notes = format!(
        "Flux package {} {} (sha256:{})",
        prepared.release.package, prepared.release.version, prepared.release.sha256
    );
    let create_args = vec![
        "release".to_string(),
        "create".to_string(),
        tag.clone(),
        prepared.archive.to_string_lossy().into_owned(),
        "--repo".to_string(),
        repository.to_string(),
        "--title".to_string(),
        title,
        "--notes".to_string(),
        notes,
    ];
    let output = github_raw(&create_args, Some(work))
        .map_err(|error| CliError::Message(format!("failed to run gh: {error}")))?;
    if output.status.success() {
        return Ok(());
    }

    let existing = work.join("existing-release");
    let _ = fs::remove_dir_all(&existing);
    fs::create_dir_all(&existing).map_err(|error| {
        CliError::Message(format!(
            "failed to create release verification directory '{}': {error}",
            existing.display()
        ))
    })?;
    let archive_name = prepared
        .archive
        .file_name()
        .and_then(|name| name.to_str())
        .expect("prepared archive has a UTF-8 file name");
    let download_args = vec![
        "release".to_string(),
        "download".to_string(),
        tag,
        "--repo".to_string(),
        repository.to_string(),
        "--pattern".to_string(),
        archive_name.to_string(),
        "--dir".to_string(),
        existing.to_string_lossy().into_owned(),
    ];
    let download = github_raw(&download_args, Some(work))
        .map_err(|error| CliError::Message(format!("failed to run gh: {error}")))?;
    if !download.status.success() {
        let create_error = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let download_error = String::from_utf8_lossy(&download.stderr).trim().to_string();
        return Err(CliError::Message(format!(
            "failed to create GitHub Release: {create_error}; existing-release verification also failed: {download_error}"
        )));
    }
    let existing_archive = existing.join(archive_name);
    let digest = fluxc::package_ecosystem::sha256_file(&existing_archive)
        .map_err(|error| CliError::Message(error.to_string()))?;
    if digest != prepared.release.sha256 {
        return Err(CliError::Message(format!(
            "published package version {} {} is immutable: GitHub Release asset hash is {digest}, expected {}",
            prepared.release.package, prepared.release.version, prepared.release.sha256
        )));
    }
    Ok(())
}

fn submit_registry_publish(
    registry_repository: &str,
    publisher_login: &str,
    prepared: &fluxc::package_ecosystem::PreparedRegistryPublish,
    work: &Path,
) -> Result<Option<String>, CliError> {
    let (registry_owner, registry_name) = github_repository_parts(registry_repository)?;
    let base = command_output_text(
        "gh",
        &[
            "repo".to_string(),
            "view".to_string(),
            registry_repository.to_string(),
            "--json".to_string(),
            "defaultBranchRef".to_string(),
            "--jq".to_string(),
            ".defaultBranchRef.name".to_string(),
        ],
        None,
    )?;
    if base.is_empty() {
        return Err(CliError::Message(
            "registry repository has no default branch".to_string(),
        ));
    }

    if publisher_login != registry_owner {
        let fork = format!("{publisher_login}/{registry_name}");
        let exists = github_raw(
            &[
                "repo".to_string(),
                "view".to_string(),
                fork.clone(),
                "--json".to_string(),
                "nameWithOwner".to_string(),
            ],
            None,
        )
        .map_err(|error| CliError::Message(format!("failed to run gh: {error}")))?;
        if !exists.status.success() {
            command_output_text(
                "gh",
                &[
                    "repo".to_string(),
                    "fork".to_string(),
                    registry_repository.to_string(),
                    "--clone=false".to_string(),
                ],
                None,
            )?;
        }
    }

    let checkout = work.join("registry");
    command_output_text(
        "gh",
        &[
            "repo".to_string(),
            "clone".to_string(),
            registry_repository.to_string(),
            checkout.to_string_lossy().into_owned(),
            "--".to_string(),
            "--quiet".to_string(),
        ],
        None,
    )?;
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let branch = format!(
        "flux-publish-{}-{}-{nonce}",
        prepared.release.package, prepared.release.version
    );
    command_output_text(
        "git",
        &["checkout".to_string(), "-b".to_string(), branch.clone()],
        Some(&checkout),
    )?;
    fluxc::package_ecosystem::write_registry_release(&checkout, &prepared.release)
        .map_err(|error| CliError::Message(error.to_string()))?;
    fluxc::package_ecosystem::validate_registry_index(&checkout)
        .map_err(|error| CliError::Message(format!("registry index validation failed: {error}")))?;
    let status = command_output_text(
        "git",
        &["status".to_string(), "--porcelain".to_string()],
        Some(&checkout),
    )?;
    if status.is_empty() {
        return Ok(None);
    }
    command_output_text(
        "git",
        &["add".to_string(), prepared.release.package.clone()],
        Some(&checkout),
    )?;
    command_output_text(
        "git",
        &[
            "-c".to_string(),
            "user.name=Flux Registry Publisher".to_string(),
            "-c".to_string(),
            "user.email=flux-registry@users.noreply.github.com".to_string(),
            "commit".to_string(),
            "-m".to_string(),
            format!(
                "Publish {} {}",
                prepared.release.package, prepared.release.version
            ),
        ],
        Some(&checkout),
    )?;

    let head = if publisher_login == registry_owner {
        command_output_text(
            "git",
            &["push".to_string(), "origin".to_string(), branch.clone()],
            Some(&checkout),
        )?;
        branch.clone()
    } else {
        let fork_url = format!("https://github.com/{publisher_login}/{registry_name}.git");
        command_output_text(
            "git",
            &[
                "remote".to_string(),
                "add".to_string(),
                "publisher".to_string(),
                fork_url,
            ],
            Some(&checkout),
        )?;
        command_output_text(
            "git",
            &["push".to_string(), "publisher".to_string(), branch.clone()],
            Some(&checkout),
        )?;
        format!("{publisher_login}:{branch}")
    };

    let pr = command_output_text(
        "gh",
        &[
            "pr".to_string(),
            "create".to_string(),
            "--repo".to_string(),
            registry_repository.to_string(),
            "--base".to_string(),
            base,
            "--head".to_string(),
            head,
            "--title".to_string(),
            format!(
                "Publish {} {}",
                prepared.release.package, prepared.release.version
            ),
            "--body".to_string(),
            format!(
                "Publishes `{}` `{}` with SHA-256 `{}`. Generated by `flux publish package`.",
                prepared.release.package, prepared.release.version, prepared.release.sha256
            ),
        ],
        Some(&checkout),
    )?;
    Ok((!pr.is_empty()).then_some(pr))
}

fn publish_registry_package_command(args: &[String]) -> Result<(), CliError> {
    let options = registry_publish_options(args)?;
    let package_root = package_root_for_publish(&options.target)?;
    let manifest_path = package_root.join("flux.toml");
    let manifest = fluxc::project::read_manifest(&manifest_path).map_err(|diagnostics| {
        diagnostics
            .into_iter()
            .map(|diagnostic| diagnostic.to_string())
            .collect::<Vec<_>>()
            .join("\n")
    })?;
    let version = manifest.version.as_deref().ok_or_else(|| {
        CliError::Message("published packages require an explicit [package].version".to_string())
    })?;

    fluxc::project::ensure_lockfile(&options.target, false).map_err(|diagnostics| {
        diagnostics
            .into_iter()
            .map(|diagnostic| diagnostic.message)
            .collect::<Vec<_>>()
            .join("\n")
    })?;
    let (diagnostics, _) = fluxc::project::check_with_sources(&options.target);
    if !diagnostics.is_empty() {
        return Err(CliError::Message(
            diagnostics
                .into_iter()
                .map(|diagnostic| diagnostic.message)
                .collect::<Vec<_>>()
                .join("\n"),
        ));
    }
    run_tests(
        &options.target,
        TestOptions {
            mode: BuildMode::Debug,
            coverage: false,
            deterministic_time: false,
            ui: false,
            accessibility: false,
            locked: true,
        },
    )?;

    command_output_text(
        "gh",
        &["auth".to_string(), "status".to_string()],
        Some(&package_root),
    )?;
    let publisher_login = command_output_text(
        "gh",
        &[
            "api".to_string(),
            "user".to_string(),
            "--jq".to_string(),
            ".login".to_string(),
        ],
        Some(&package_root),
    )?;
    let repository = match options.repository {
        Some(repository) => repository,
        None => command_output_text(
            "gh",
            &[
                "repo".to_string(),
                "view".to_string(),
                "--json".to_string(),
                "nameWithOwner".to_string(),
                "--jq".to_string(),
                ".nameWithOwner".to_string(),
            ],
            Some(&package_root),
        )?,
    };
    let (owner, _) = github_repository_parts(&repository)?;
    let registry_repository = options
        .registry_repository
        .or_else(|| env::var("FLUX_REGISTRY_GITHUB_REPO").ok())
        .unwrap_or_else(|| {
            fluxc::package_ecosystem::DEFAULT_REGISTRY_GITHUB_REPOSITORY.to_string()
        });
    github_repository_parts(&registry_repository)?;

    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let work = env::temp_dir().join(format!(
        "flux-publish-{}-{version}-{}-{nonce}",
        manifest.name,
        std::process::id()
    ));
    fs::create_dir_all(&work).map_err(|error| {
        CliError::Message(format!(
            "failed to create package publish workspace '{}': {error}",
            work.display()
        ))
    })?;
    let result = (|| {
        let repository_url = format!("https://github.com/{repository}");
        let prepared = fluxc::package_ecosystem::prepare_registry_publish(
            &package_root,
            owner,
            &repository_url,
            &work,
        )
        .map_err(|error| CliError::Message(error.to_string()))?;
        ensure_github_release(&repository, &prepared, &work)?;
        let pr = submit_registry_publish(&registry_repository, &publisher_login, &prepared, &work)?;
        println!(
            "published package: {} {} sha256:{}",
            prepared.release.package, prepared.release.version, prepared.release.sha256
        );
        println!(
            "release: {}/releases/tag/v{}",
            repository_url, prepared.release.version
        );
        if let Some(pr) = pr {
            println!("registry PR: {pr}");
        } else {
            println!("registry: metadata already present");
        }
        Ok(())
    })();
    let _ = fs::remove_dir_all(&work);
    result
}

fn validate_android_publish_manifest(
    manifest: &fluxc::project::PackageManifest,
) -> Result<(), String> {
    if manifest.version.is_none() {
        return Err(
            "Android publishing requires an explicit non-empty [package].version for Play versionName"
                .to_string(),
        );
    }
    if manifest.android.target_sdk < 36 {
        return Err(format!(
            "Android publishing requires [android].target_sdk >= 36 for the current Google Play phone/tablet submission requirement; got {}",
            manifest.android.target_sdk
        ));
    }
    if manifest.android.keystore.is_none() || manifest.android.key_alias.is_none() {
        return Err(
            "Android publishing requires [android].keystore and [android].key_alias; development signing keys are never accepted by 'publish android'"
                .to_string(),
        );
    }
    Ok(())
}

fn publish_android_command(args: &[String]) -> Result<(), CliError> {
    let options = android_publish_options(args)?;
    let manifest_path = if options.target.is_dir() {
        options.target.join("flux.toml")
    } else if options.target.file_name().and_then(|name| name.to_str()) == Some("flux.toml") {
        options.target.clone()
    } else {
        return Err(CliError::Message(
            "Android publishing requires a manifest-backed package directory or flux.toml"
                .to_string(),
        ));
    };
    let manifest = fluxc::project::read_manifest(&manifest_path).map_err(|diagnostics| {
        diagnostics
            .into_iter()
            .map(|diagnostic| diagnostic.to_string())
            .collect::<Vec<_>>()
            .join("\n")
    })?;
    validate_android_publish_manifest(&manifest)?;
    android_signing_config(&manifest, BuildMode::Release)?;

    let mut build_args = vec![options.target.to_string_lossy().into_owned()];
    if let Some(output) = options.output.as_ref() {
        build_args.push("-o".to_string());
        build_args.push(output.to_string_lossy().into_owned());
    }
    build_args.push("--format".to_string());
    build_args.push("aab".to_string());
    let built = build_android_command(&build_args, BuildMode::Release, false, false)?;
    verify_android_publish_aab(&built.artifact)?;

    let version = manifest
        .version
        .as_deref()
        .expect("publish version preflight");
    if options.json {
        println!(
            "{{\"ok\":true,\"artifact\":{},\"application_id\":{},\"version\":{},\"version_code\":{},\"target_sdk\":{},\"format\":\"aab\",\"mode\":\"release\",\"verified\":true}}",
            json_string(&built.artifact.to_string_lossy()),
            json_string(&manifest.android.application_id),
            json_string(version),
            manifest.android.version_code,
            manifest.android.target_sdk,
        );
    } else {
        println!(
            "prepared Google Play upload bundle: {}",
            built.artifact.display()
        );
        println!("  application id: {}", manifest.android.application_id);
        println!(
            "  version: {} (code {})",
            version, manifest.android.version_code
        );
        println!("  target API: {}", manifest.android.target_sdk);
        println!("  signing: configured release/upload key");
        println!("  verification: bundletool validate + jarsigner signature check");
    }
    Ok(())
}

fn verify_android_publish_aab(output: &Path) -> Result<(), CliError> {
    let bundletool = find_android_bundletool()?;
    run_checked(
        Command::new("java")
            .arg("-jar")
            .arg(bundletool)
            .arg("validate")
            .arg(format!("--bundle={}", output.display())),
        "bundletool validate",
    )?;
    run_checked(
        Command::new("jarsigner").arg("-verify").arg(output),
        "jarsigner verify",
    )?;
    Ok(())
}

fn publish_windows_command(args: &[String]) -> Result<(), CliError> {
    let options = windows_publish_options(args)?;
    validate_msix_certificate(&options.certificate)?;
    validate_msix_publisher(&options.publisher)?;
    let manifest_path = if options.target.is_dir() {
        options.target.join("flux.toml")
    } else {
        options.target.clone()
    };
    let manifest = fluxc::project::read_manifest(&manifest_path).map_err(|diagnostics| {
        diagnostics
            .into_iter()
            .map(|diagnostic| diagnostic.to_string())
            .collect::<Vec<_>>()
            .join("\n")
    })?;
    let default_artifact = manifest
        .path
        .parent()
        .expect("canonical manifest has a parent")
        .join("dist")
        .join(format!(
            "{}.msix",
            package_artifact_name(
                &manifest.name,
                manifest.version.as_deref(),
                Some(&options.native_target),
            )?
        ));

    let mut package_args = vec![
        options.target.to_string_lossy().into_owned(),
        "--format".to_string(),
        "msix".to_string(),
        "--target".to_string(),
        options.native_target.clone(),
        "--certificate".to_string(),
        options.certificate.to_string_lossy().into_owned(),
        "--publisher".to_string(),
        options.publisher.clone(),
    ];
    if let Some(output) = options.output.as_ref() {
        package_args.extend(["-o".to_string(), output.to_string_lossy().into_owned()]);
    }
    package_target(&options.target, package_options(&package_args)?)?;
    let artifact = options.output.unwrap_or(default_artifact);
    if options.json {
        println!(
            "{{\"ok\":true,\"artifact\":{},\"target\":{},\"publisher\":{},\"format\":\"msix\",\"mode\":\"release\",\"signed\":true,\"verified\":true}}",
            json_string(&artifact.to_string_lossy()),
            json_string(&options.native_target),
            json_string(&options.publisher),
        );
    } else {
        println!(
            "prepared Microsoft Store MSIX package: {}",
            artifact.display()
        );
        println!("  target: {}", options.native_target);
        println!("  publisher: {}", options.publisher);
        println!("  signing: SHA-256 certificate signature");
        println!("  verification: signtool verify");
        println!("  next step: upload the verified artifact through Partner Center");
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum AndroidRunTarget {
    Adb(String),
    Waydroid,
}

fn select_android_run_target(
    build_abi: AndroidAbi,
    ready_devices: &[(AdbDevice, Option<AndroidAbi>)],
    waydroid_is_running: bool,
    waydroid_abi: Option<AndroidAbi>,
    requested_device: Option<&str>,
) -> Result<AndroidRunTarget, String> {
    if let Some(requested) = requested_device {
        if requested.eq_ignore_ascii_case("waydroid") {
            if !waydroid_is_running {
                return Err("requested Android device 'waydroid' is not running".to_string());
            }
            if let Some(runtime_abi) = waydroid_abi
                && runtime_abi != build_abi
            {
                return Err(format!(
                    "Android artifact ABI {} does not match requested Waydroid runtime ABI {}",
                    build_abi.name(),
                    runtime_abi.name()
                ));
            }
            return Ok(AndroidRunTarget::Waydroid);
        }

        let Some((device, runtime_abi)) = ready_devices
            .iter()
            .find(|(device, _)| device.serial == requested)
        else {
            let available = ready_devices
                .iter()
                .map(|(device, _)| device.serial.as_str())
                .collect::<Vec<_>>();
            return Err(if available.is_empty() {
                format!("requested adb device '{requested}' is not ready; no adb devices are ready")
            } else {
                format!(
                    "requested adb device '{requested}' is not ready; ready devices: {}",
                    available.join(", ")
                )
            });
        };
        if let Some(runtime_abi) = runtime_abi
            && *runtime_abi != build_abi
        {
            return Err(format!(
                "Android artifact ABI {} does not match requested adb device {} ABI {}",
                build_abi.name(),
                device.serial,
                runtime_abi.name()
            ));
        }
        return Ok(AndroidRunTarget::Adb(device.serial.clone()));
    }

    let matching_adb = ready_devices
        .iter()
        .filter(|(_, abi)| *abi == Some(build_abi))
        .collect::<Vec<_>>();
    if let [entry] = matching_adb.as_slice() {
        return Ok(AndroidRunTarget::Adb(entry.0.serial.clone()));
    }
    if matching_adb.len() > 1 {
        return Err(format!(
            "multiple adb Android devices match ABI {} ({}); rerun with '--device <serial>' to select one explicitly",
            build_abi.name(),
            matching_adb
                .iter()
                .map(|(device, _)| device.serial.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if waydroid_is_running && waydroid_abi == Some(build_abi) {
        return Ok(AndroidRunTarget::Waydroid);
    }
    if ready_devices.len() == 1 && ready_devices[0].1.is_none() && !waydroid_is_running {
        return Ok(AndroidRunTarget::Adb(ready_devices[0].0.serial.clone()));
    }
    if ready_devices.is_empty() && waydroid_is_running && waydroid_abi.is_none() {
        return Ok(AndroidRunTarget::Waydroid);
    }

    let mut available = ready_devices
        .iter()
        .map(|(device, abi)| match abi {
            Some(abi) => format!("adb {} ({})", device.serial, abi.name()),
            None => format!("adb {} (unknown ABI)", device.serial),
        })
        .collect::<Vec<_>>();
    if waydroid_is_running {
        available.push(match waydroid_abi {
            Some(abi) => format!("Waydroid ({})", abi.name()),
            None => "Waydroid (unknown ABI)".to_string(),
        });
    }
    if available.is_empty() {
        return Err(
            "no runnable Android device found; connect one through adb or start Waydroid"
                .to_string(),
        );
    }
    Err(format!(
        "Android artifact ABI {} does not match an available runtime: {}",
        build_abi.name(),
        available.join(", ")
    ))
}

fn run_android_apk(build: &AndroidBuildResult) -> Result<(), CliError> {
    debug_assert_eq!(build.kind, AndroidArtifactKind::Apk);
    let requested_device = build.device.as_deref();
    let requested_waydroid =
        requested_device.is_some_and(|device| device.eq_ignore_ascii_case("waydroid"));
    let ready_devices = if requested_waydroid {
        Vec::new()
    } else {
        adb_devices()
            .unwrap_or_default()
            .into_iter()
            .filter(|device| {
                device.status == "device"
                    && requested_device.is_none_or(|requested| device.serial == requested)
            })
            .map(|device| {
                let abi = adb_device_abi(&device.serial);
                (device, abi)
            })
            .collect::<Vec<_>>()
    };
    let probe_waydroid = requested_waydroid || requested_device.is_none();
    let waydroid_is_running = probe_waydroid && waydroid_running().unwrap_or(false);
    let waydroid_abi = waydroid_is_running.then(waydroid_runtime_abi).flatten();
    match select_android_run_target(
        build.abi,
        &ready_devices,
        waydroid_is_running,
        waydroid_abi,
        build.device.as_deref(),
    )
    .map_err(CliError::Message)?
    {
        AndroidRunTarget::Adb(serial) => run_android_apk_adb(build, &serial),
        AndroidRunTarget::Waydroid => run_android_apk_waydroid(build),
    }
}

fn run_android_apk_adb(build: &AndroidBuildResult, serial: &str) -> Result<(), CliError> {
    let adb = adb_path();
    let install = output_with_timeout(
        Command::new(&adb)
            .args(["-s", serial, "install", "-r"])
            .arg(&build.artifact),
        Duration::from_secs(120),
    )
    .map_err(|error| format!("failed to launch adb: {error}"))?
    .ok_or_else(|| {
        CliError::Message(format!(
            "adb install timed out after 120 seconds for {serial}; verify the device connection and retry"
        ))
    })?;
    if !install.status.success() {
        return Err(CliError::Message(format!(
            "adb install failed for {serial}:\n{}",
            String::from_utf8_lossy(&install.stderr)
        )));
    }
    let component = format!("{}/{}", build.application_id, build.activity_name);
    let launch = output_with_timeout(
        Command::new(&adb)
            .args(["-s", serial, "shell", "am", "start", "-W", "-n"])
            .arg(&component),
        Duration::from_secs(30),
    )
    .map_err(|error| format!("failed to launch Android application through adb: {error}"))?
    .ok_or_else(|| {
        CliError::Message(format!(
            "adb launch timed out after 30 seconds for {serial} ({component})"
        ))
    })?;
    let launch_stdout = String::from_utf8_lossy(&launch.stdout);
    let launch_stderr = String::from_utf8_lossy(&launch.stderr);
    if !launch.status.success()
        || launch_stdout.contains("Error:")
        || launch_stderr.contains("Error:")
    {
        return Err(CliError::Message(format!(
            "adb launch failed for {serial} ({component}):\n{launch_stdout}{launch_stderr}"
        )));
    }
    println!(
        "launched Android app on adb device {serial}: {}",
        build.application_id
    );
    Ok(())
}

fn run_android_apk_waydroid(build: &AndroidBuildResult) -> Result<(), CliError> {
    run_checked_with_timeout(
        Command::new("waydroid")
            .args(["app", "install"])
            .arg(&build.artifact),
        "Waydroid install",
        Duration::from_secs(120),
    )?;
    run_checked_with_timeout(
        Command::new("waydroid")
            .args(["app", "launch"])
            .arg(&build.application_id),
        "Waydroid launch",
        Duration::from_secs(30),
    )?;
    println!("launched Android app on Waydroid: {}", build.application_id);
    Ok(())
}

fn package_target(target: &Path, options: PackageOptions) -> Result<(), CliError> {
    fluxc::project::ensure_lockfile(target, options.locked).map_err(|diagnostics| {
        diagnostics
            .into_iter()
            .map(|diagnostic| diagnostic.message)
            .collect::<Vec<_>>()
            .join("\n")
    })?;
    let manifest_path = if target.is_dir() {
        target.join("flux.toml")
    } else if target.file_name().and_then(|name| name.to_str()) == Some("flux.toml") {
        target.to_path_buf()
    } else {
        return Err(CliError::Message(
            "package requires a manifest-backed package directory or flux.toml".to_string(),
        ));
    };
    let manifest = fluxc::project::read_manifest(&manifest_path).map_err(|diagnostics| {
        diagnostics
            .into_iter()
            .map(|diagnostic| diagnostic.to_string())
            .collect::<Vec<_>>()
            .join("\n")
    })?;
    let package_root = manifest
        .path
        .parent()
        .expect("canonical manifest has a parent");
    let artifact_name = package_artifact_name(
        &manifest.name,
        manifest.version.as_deref(),
        options.native_target.triple.as_deref(),
    )?;
    let default_output = match options.format {
        PackageFormat::Directory => package_root.join("dist").join(&artifact_name),
        PackageFormat::TarGz => package_root
            .join("dist")
            .join(format!("{artifact_name}.tar.gz")),
        PackageFormat::Container => package_root
            .join("dist")
            .join(format!("{artifact_name}-container")),
        PackageFormat::Systemd => package_root
            .join("dist")
            .join(format!("{artifact_name}-systemd")),
        PackageFormat::Static => package_root
            .join("dist")
            .join(format!("{artifact_name}-static")),
        PackageFormat::Msix => package_root
            .join("dist")
            .join(format!("{artifact_name}.msix")),
    };
    let output = options.output.unwrap_or(default_output);
    if output.exists() {
        return Err(CliError::Message(format!(
            "package output '{}' already exists; remove it or choose another path with -o",
            output.display()
        )));
    }

    if matches!(
        options.format,
        PackageFormat::Container | PackageFormat::Systemd | PackageFormat::Static
    ) {
        let analysis = fluxc::project::analyze(&manifest.path).map_err(|diagnostics| {
            diagnostics
                .into_iter()
                .map(|diagnostic| diagnostic.to_string())
                .collect::<Vec<_>>()
                .join("\n")
        })?;
        if analysis.program.application.is_some() {
            let format = match options.format {
                PackageFormat::Container => "container",
                PackageFormat::Systemd => "systemd",
                PackageFormat::Static => "static",
                _ => unreachable!(),
            };
            return Err(CliError::Message(format!(
                "{format} packaging currently supports headless 'fn main() -> i64' packages only"
            )));
        }
    }

    let sources = validate_project(&manifest.path)?;
    let codegen_target = options.native_target.codegen_target();
    let generated = match fluxc::project::analyze_for_target(&manifest.path, codegen_target)
        .and_then(|analysis| {
            analysis
                .emit_c_cached_for_target(&manifest.path, codegen_target)
                .map_err(|error| vec![error])
        }) {
        Ok(generated) => generated,
        Err(diagnostics) => {
            report_diagnostics(&manifest.path, &diagnostics, &sources);
            return Err(CliError::Reported);
        }
    };

    match options.format {
        PackageFormat::Directory => {
            build_package_directory(
                &manifest,
                &generated,
                &output,
                options.mode,
                &options.native_target,
            )?;
        }
        PackageFormat::TarGz => {
            command_first_line("tar", &["--version"]).map_err(|message| {
                CliError::Message(format!("Flux tar.gz packaging requires tar: {message}"))
            })?;
            if let Some(parent) = output.parent()
                && !parent.as_os_str().is_empty()
            {
                fs::create_dir_all(parent).map_err(|error| {
                    format!(
                        "failed to create package output directory '{}': {error}",
                        parent.display()
                    )
                })?;
            }
            let staging_root = package_staging_dir();
            let staged_bundle = staging_root.join(&artifact_name);
            let result = (|| -> Result<(), CliError> {
                fs::create_dir_all(&staging_root).map_err(|error| {
                    format!("failed to create package staging directory: {error}")
                })?;
                build_package_directory(
                    &manifest,
                    &generated,
                    &staged_bundle,
                    options.mode,
                    &options.native_target,
                )?;
                run_checked(
                    Command::new("tar")
                        .args([
                            "--sort=name",
                            "--mtime=@0",
                            "--owner=0",
                            "--group=0",
                            "--numeric-owner",
                            "-czf",
                        ])
                        .arg(&output)
                        .arg("-C")
                        .arg(&staging_root)
                        .arg(&artifact_name),
                    "tar.gz package archive",
                )?;
                Ok(())
            })();
            let _ = fs::remove_dir_all(&staging_root);
            if let Err(error) = result {
                let _ = fs::remove_file(&output);
                return Err(error);
            }
        }
        PackageFormat::Container => {
            build_container_context(
                &generated,
                &output,
                options.mode,
                &options.native_target,
                &manifest.native,
            )?;
        }
        PackageFormat::Systemd => {
            build_systemd_bundle(
                &manifest.name,
                &generated,
                &output,
                options.mode,
                &options.native_target,
                &manifest.native,
            )?;
        }
        PackageFormat::Static => {
            build_static_executable(
                &generated,
                &output,
                options.mode,
                &options.native_target,
                &manifest.native,
            )?;
        }
        PackageFormat::Msix => {
            build_msix_bundle(
                &manifest,
                &generated,
                &output,
                options.mode,
                &options.native_target,
                options.msix_certificate.as_deref(),
                options.msix_publisher.as_deref(),
            )?;
        }
    }
    println!("packaged ({}): {}", options.mode.name(), output.display());
    Ok(())
}

fn build_workspace_targets(target: &Path, options: BuildOptions) -> Result<(), CliError> {
    let targets = fluxc::project::workspace_package_targets(target).map_err(|diagnostics| {
        diagnostics
            .into_iter()
            .map(|diagnostic| diagnostic.message)
            .collect::<Vec<_>>()
            .join("\n")
    })?;
    if targets.len() > 1 && options.output.is_some() {
        return Err(CliError::Message(
            "workspace builds cannot use a single explicit '-o' output; each package uses its default dist path"
                .to_string(),
        ));
    }
    if targets.len() > 1 && options.reproducibility.is_some() {
        return Err(CliError::Message(
            "workspace builds cannot use one shared reproducibility metadata path; build each member separately"
                .to_string(),
        ));
    }
    for package in targets {
        fluxc::project::ensure_lockfile(&package, options.locked).map_err(|diagnostics| {
            diagnostics
                .into_iter()
                .map(|diagnostic| diagnostic.message)
                .collect::<Vec<_>>()
                .join("\n")
        })?;
        build_native_target(
            &package,
            options.output.clone(),
            options.reproducibility.clone(),
            options.mode,
            options.native_target.clone(),
        )?;
    }
    Ok(())
}

fn build_native_target(
    path: &Path,
    explicit_output: Option<PathBuf>,
    reproducibility: Option<PathBuf>,
    mode: BuildMode,
    native_target: NativeTargetOptions,
) -> Result<(), CliError> {
    let native_package = native_package_config_for_target(path)?;
    let sources = validate_project(path)?;
    if let Some(output) = explicit_output.as_ref()
        && let Ok(output) = fs::canonicalize(output)
        && let Some(source) = sources.iter().find(|source| {
            fs::canonicalize(&source.path).is_ok_and(|source_path| source_path == output)
        })
    {
        return Err(CliError::Message(format!(
            "refusing to overwrite Flux source '{}' with build output",
            source.path.display()
        )));
    }
    let codegen_target = native_target.codegen_target();
    let generated =
        match fluxc::project::analyze_for_target(path, codegen_target).and_then(|analysis| {
            // Keep ordinary builds on the same durable target-aware generated-C
            // cache used by the development runner. This avoids repeating the
            // most expensive semantic-to-native step when only the native
            // compilation output (or a later build invocation) is needed.
            analysis
                .emit_c_cached_for_target(path, codegen_target)
                .map_err(|error| vec![error])
        }) {
            Ok(generated) => generated,
            Err(diagnostics) => {
                report_diagnostics(path, &diagnostics, &sources);
                return Err(CliError::Reported);
            }
        };
    let output = if let Some(output) = explicit_output {
        output
    } else {
        let entry = fluxc::project::resolve_entry(path).map_err(|diagnostics| {
            diagnostics
                .into_iter()
                .map(|diagnostic| diagnostic.to_string())
                .collect::<Vec<_>>()
                .join("\n")
        })?;
        default_binary_path(&entry)
    };
    build_native_configured(
        &generated,
        &output,
        mode,
        NativeInstrumentation::None,
        &native_target,
        native_package.as_ref(),
        false,
    )?;
    if let Some(metadata) = reproducibility {
        write_reproducibility_metadata(&metadata, &output, path, &generated, mode, &native_target)?;
    }
    println!("built ({}): {}", mode.name(), output.display());
    Ok(())
}

fn build_package_directory(
    manifest: &fluxc::project::PackageManifest,
    generated: &str,
    output: &Path,
    mode: BuildMode,
    native_target: &NativeTargetOptions,
) -> Result<(), CliError> {
    fs::create_dir_all(output)
        .map_err(|error| format!("failed to create package '{}': {error}", output.display()))?;
    let binary_name = if native_target.codegen_target() == fluxc::codegen::NativeTarget::Windows {
        format!("{}.exe", manifest.name)
    } else {
        manifest.name.clone()
    };
    let binary = output.join(&binary_name);
    if let Err(error) = build_native_configured(
        generated,
        &binary,
        mode,
        NativeInstrumentation::None,
        native_target,
        Some(&manifest.native),
        false,
    ) {
        let _ = fs::remove_dir_all(output);
        return Err(CliError::Message(error));
    }
    if let Err(error) = fs::copy(&manifest.path, output.join("flux.toml")) {
        let _ = fs::remove_dir_all(output);
        return Err(CliError::Message(format!(
            "failed to copy package manifest: {error}"
        )));
    }
    if let Err(error) = stage_package_assets(manifest, output) {
        let _ = fs::remove_dir_all(output);
        return Err(error);
    }
    if native_target.codegen_target() == fluxc::codegen::NativeTarget::Linux
        && (!manifest.linux.uri_schemes.is_empty() || !manifest.linux.file_associations.is_empty())
    {
        let applications = output.join("share/applications");
        fs::create_dir_all(&applications)
            .map_err(|error| format!("failed to create desktop metadata directory: {error}"))?;
        let desktop = linux_desktop_entry(
            &manifest.name,
            &manifest.linux.uri_schemes,
            &manifest.linux.file_associations,
        );
        fs::write(
            applications.join(format!("{}.desktop", manifest.name)),
            desktop,
        )
        .map_err(|error| format!("failed to write desktop metadata: {error}"))?;
    }
    Ok(())
}

fn msix_version(manifest: &fluxc::project::PackageManifest) -> Result<String, CliError> {
    let version = manifest.version.as_deref().unwrap_or("0.0.0");
    let mut components = version.split(['.', '-']);
    let major = components
        .next()
        .and_then(|value| value.parse::<u64>().ok())
        .ok_or_else(|| {
            CliError::Message(
                "MSIX package versions must start with numeric SemVer components".to_string(),
            )
        })?;
    let minor = components
        .next()
        .and_then(|value| value.parse::<u64>().ok())
        .ok_or_else(|| {
            CliError::Message("MSIX package versions must include major.minor.patch".to_string())
        })?;
    let patch = components
        .next()
        .and_then(|value| value.parse::<u64>().ok())
        .ok_or_else(|| {
            CliError::Message("MSIX package versions must include major.minor.patch".to_string())
        })?;
    if major > u64::from(u16::MAX) || minor > u64::from(u16::MAX) || patch > u64::from(u16::MAX) {
        return Err(CliError::Message(
            "MSIX package version components must fit within 16-bit unsigned integers".to_string(),
        ));
    }
    Ok(format!("{major}.{minor}.{patch}.0"))
}

fn msix_manifest_xml(
    manifest: &fluxc::project::PackageManifest,
    executable: &str,
    publisher_identity: Option<&str>,
) -> Result<String, CliError> {
    let version = msix_version(manifest)?;
    let name = xml_escape(&manifest.name);
    let publisher_identity = publisher_identity.unwrap_or("CN=Flux Development");
    validate_msix_publisher(publisher_identity)?;
    let publisher = xml_escape(publisher_identity);
    let executable = xml_escape(executable);
    Ok(format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<Package xmlns=\"http://schemas.microsoft.com/appx/manifest/foundation/windows10\" xmlns:uap=\"http://schemas.microsoft.com/appx/manifest/uap/windows10\" xmlns:rescap=\"http://schemas.microsoft.com/appx/manifest/foundation/windows10/restrictedcapabilities\" IgnorableNamespaces=\"uap rescap\">\n  <Identity Name=\"{name}\" Publisher=\"{publisher}\" Version=\"{version}\" />\n  <Properties>\n    <DisplayName>{name}</DisplayName>\n    <PublisherDisplayName>{publisher}</PublisherDisplayName>\n    <Description>{name} built by Flux</Description>\n    <Logo>Assets\\StoreLogo.png</Logo>\n  </Properties>\n  <Resources><Resource Language=\"en-us\" /></Resources>\n  <Dependencies><TargetDeviceFamily Name=\"Windows.Desktop\" MinVersion=\"10.0.14316.0\" MaxVersionTested=\"10.0.19041.0\" /></Dependencies>\n  <Applications>\n    <Application Id=\"App\" Executable=\"{executable}\" EntryPoint=\"Windows.FullTrustApplication\">\n      <uap:VisualElements AppListEntry=\"none\" DisplayName=\"{name}\" Description=\"{name} built by Flux\" Square44x44Logo=\"Assets\\Square44x44Logo.png\" Square150x150Logo=\"Assets\\Square150x150Logo.png\" BackgroundColor=\"transparent\" />\n    </Application>\n  </Applications>\n  <Capabilities><rescap:Capability Name=\"runFullTrust\" /></Capabilities>\n</Package>\n"
    ))
}

fn validate_msix_publisher(value: &str) -> Result<(), CliError> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(CliError::Message(
            "MSIX publisher identity must not be empty".to_string(),
        ));
    }
    if trimmed != value {
        return Err(CliError::Message(
            "MSIX publisher identity must not have leading or trailing whitespace".to_string(),
        ));
    }
    if !value.starts_with("CN=") || value[3..].trim().is_empty() {
        return Err(CliError::Message(
            "MSIX publisher identity must use a non-empty certificate subject such as 'CN=Example Publisher'"
                .to_string(),
        ));
    }
    if value.chars().any(|character| character.is_control()) {
        return Err(CliError::Message(
            "MSIX publisher identity must not contain control characters".to_string(),
        ));
    }
    Ok(())
}

fn validate_msix_certificate(path: &Path) -> Result<(), CliError> {
    let metadata = fs::metadata(path).map_err(|error| {
        CliError::Message(format!(
            "MSIX signing certificate '{}' cannot be read: {error}",
            path.display()
        ))
    })?;
    if !metadata.is_file() {
        return Err(CliError::Message(format!(
            "MSIX signing certificate '{}' must be a regular file",
            path.display()
        )));
    }
    if metadata.len() == 0 {
        return Err(CliError::Message(format!(
            "MSIX signing certificate '{}' must not be empty",
            path.display()
        )));
    }
    fs::File::open(path).map_err(|error| {
        CliError::Message(format!(
            "MSIX signing certificate '{}' cannot be opened: {error}",
            path.display()
        ))
    })?;
    Ok(())
}

fn build_msix_bundle(
    manifest: &fluxc::project::PackageManifest,
    generated: &str,
    output: &Path,
    mode: BuildMode,
    native_target: &NativeTargetOptions,
    certificate: Option<&Path>,
    publisher: Option<&str>,
) -> Result<(), CliError> {
    if native_target.codegen_target() != fluxc::codegen::NativeTarget::Windows {
        return Err(CliError::Message(
            "MSIX packaging requires a Windows Clang target such as x86_64-pc-windows-gnu"
                .to_string(),
        ));
    }
    if let Some(certificate) = certificate {
        validate_msix_certificate(certificate)?;
    }
    if let Some(parent) = output.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|error| {
            format!(
                "failed to create MSIX output directory '{}': {error}",
                parent.display()
            )
        })?;
    }
    let staging_root = package_staging_dir();
    let result = (|| -> Result<(), CliError> {
        fs::create_dir_all(&staging_root)
            .map_err(|error| format!("failed to create MSIX staging directory: {error}"))?;
        let staged = staging_root.join("package");
        build_package_directory(manifest, generated, &staged, mode, native_target)?;
        fs::create_dir_all(staged.join("Assets"))
            .map_err(|error| format!("failed to create MSIX asset directory: {error}"))?;
        fs::write(
            staged.join("AppxManifest.xml"),
            msix_manifest_xml(manifest, &format!("{}.exe", manifest.name), publisher)?,
        )
        .map_err(|error| format!("failed to write AppxManifest.xml: {error}"))?;
        const EMPTY_PNG: &[u8] = &[
            137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1,
            8, 6, 0, 0, 0, 31, 21, 196, 137, 0, 0, 0, 13, 73, 68, 65, 84, 120, 156, 99, 248, 207,
            192, 240, 31, 0, 5, 0, 1, 255, 137, 153, 61, 29, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66,
            96, 130,
        ];
        for name in [
            "StoreLogo.png",
            "Square44x44Logo.png",
            "Square150x150Logo.png",
        ] {
            fs::write(staged.join("Assets").join(name), EMPTY_PNG)
                .map_err(|error| format!("failed to write MSIX asset '{name}': {error}"))?;
        }
        fs::write(staged.join("[Content_Types].xml"), msix_content_types_xml())
            .map_err(|error| format!("failed to write MSIX content types: {error}"))?;
        fs::write(
            staged.join("AppxBlockMap.xml"),
            msix_block_map_xml(&staged)?,
        )
        .map_err(|error| format!("failed to write MSIX block map: {error}"))?;
        let mut files = msix_files(&staged)?;
        files.sort();
        run_checked(
            Command::new("zip")
                .current_dir(&staged)
                .args(["-X", "-0", "-q"])
                .arg(output)
                .args(files.iter().map(|path| path.as_os_str())),
            "MSIX package archive",
        )?;
        if let Some(certificate) = certificate {
            let signed_output = staging_root.join("signed.msix");
            fs::copy(output, &signed_output)
                .map_err(|error| format!("failed to stage MSIX for signing: {error}"))?;
            run_checked(
                Command::new("signtool")
                    .args(["sign", "/fd", "SHA256", "/f"])
                    .arg(certificate)
                    .arg(&signed_output),
                "MSIX package signing",
            )?;
            run_checked(
                Command::new("signtool")
                    .args(["verify", "/pa", "/all"])
                    .arg(&signed_output),
                "MSIX package signature verification",
            )?;
            fs::remove_file(output)
                .map_err(|error| format!("failed to replace unsigned MSIX: {error}"))?;
            fs::rename(&signed_output, output)
                .map_err(|error| format!("failed to publish signed MSIX: {error}"))?;
        }
        Ok(())
    })();
    let _ = fs::remove_dir_all(&staging_root);
    if let Err(error) = result {
        let _ = fs::remove_file(output);
        return Err(error);
    }
    Ok(())
}

fn msix_content_types_xml() -> &'static str {
    "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\"><Default Extension=\"xml\" ContentType=\"application/xml\"/><Default Extension=\"png\" ContentType=\"image/png\"/><Default Extension=\"exe\" ContentType=\"application/octet-stream\"/><Default Extension=\"toml\" ContentType=\"application/octet-stream\"/><Override PartName=\"/AppxManifest.xml\" ContentType=\"application/vnd.ms-appx.manifest+xml\"/><Override PartName=\"/AppxBlockMap.xml\" ContentType=\"application/vnd.ms-appx.blockmap+xml\"/></Types>\n"
}

fn msix_files(root: &Path) -> Result<Vec<PathBuf>, CliError> {
    fn visit(root: &Path, current: &Path, files: &mut Vec<PathBuf>) -> Result<(), CliError> {
        let mut entries = fs::read_dir(current)
            .map_err(|error| format!("failed to enumerate MSIX staging directory: {error}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| format!("failed to read MSIX staging entry: {error}"))?;
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let path = entry.path();
            let file_type = entry
                .file_type()
                .map_err(|error| format!("failed to inspect MSIX staging entry: {error}"))?;
            if file_type.is_dir() {
                visit(root, &path, files)?;
            } else if file_type.is_file() {
                let relative = path
                    .strip_prefix(root)
                    .map_err(|error| format!("failed to normalize MSIX path: {error}"))?
                    .to_path_buf();
                files.push(relative);
            } else {
                return Err(CliError::Message(
                    "MSIX staging contains an unsupported non-file entry".to_string(),
                ));
            }
        }
        Ok(())
    }

    let mut files = Vec::new();
    visit(root, root, &mut files)?;
    Ok(files)
}

fn msix_block_map_xml(root: &Path) -> Result<String, CliError> {
    use std::fmt::Write as _;

    let mut files = msix_files(root)?;
    files.retain(|path| {
        path != Path::new("AppxBlockMap.xml")
            && path != Path::new("AppxSignature.p7x")
            && path != Path::new("[Content_Types].xml")
    });
    files.sort();
    let mut xml = String::from(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<BlockMap xmlns=\"http://schemas.microsoft.com/appx/2010/blockmap\" HashMethod=\"http://www.w3.org/2001/04/xmlenc#sha256\">\n",
    );
    for relative in files {
        let bytes = fs::read(root.join(&relative))
            .map_err(|error| format!("failed to read MSIX block-map input: {error}"))?;
        let name = relative.to_string_lossy().replace('/', "\\");
        let local_file_header_size = 30usize
            .checked_add(name.len())
            .ok_or_else(|| CliError::Message("MSIX file name is too long".to_string()))?;
        write!(
            xml,
            "  <File Name=\"{}\" Size=\"{}\" LfhSize=\"{}\">",
            xml_escape(&name),
            bytes.len(),
            local_file_header_size
        )
        .expect("writing to String cannot fail");
        for block in bytes.chunks(64 * 1024) {
            let hash = fluxc::package_ecosystem::sha256_bytes(block);
            write!(
                xml,
                "<Block Hash=\"{}\"/>",
                base64_encode(&hex_decode(&hash)?)
            )
            .expect("writing to String cannot fail");
        }
        xml.push_str("</File>\n");
    }
    xml.push_str("</BlockMap>\n");
    Ok(xml)
}

fn hex_decode(value: &str) -> Result<Vec<u8>, CliError> {
    if !value.len().is_multiple_of(2) {
        return Err(CliError::Message(
            "MSIX block-map hash has an invalid hexadecimal length".to_string(),
        ));
    }
    value
        .as_bytes()
        .chunks_exact(2)
        .map(|pair| {
            let high = (pair[0] as char).to_digit(16).ok_or_else(|| {
                CliError::Message("MSIX block-map hash contains invalid hexadecimal".to_string())
            })?;
            let low = (pair[1] as char).to_digit(16).ok_or_else(|| {
                CliError::Message("MSIX block-map hash contains invalid hexadecimal".to_string())
            })?;
            Ok(((high << 4) | low) as u8)
        })
        .collect()
}

fn base64_encode(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut output = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let first = chunk[0] as usize;
        output.push(ALPHABET[first >> 2] as char);
        let second = if chunk.len() > 1 {
            chunk[1] as usize
        } else {
            0
        };
        output.push(ALPHABET[((first & 0x03) << 4) | (second >> 4)] as char);
        if chunk.len() > 1 {
            let third = if chunk.len() > 2 {
                chunk[2] as usize
            } else {
                0
            };
            output.push(ALPHABET[((second & 0x0f) << 2) | (third >> 6)] as char);
            if chunk.len() > 2 {
                output.push(ALPHABET[third & 0x3f] as char);
            } else {
                output.push('=');
            }
        } else {
            output.push_str("==");
        }
    }
    output
}

fn linux_desktop_entry(name: &str, uri_schemes: &[String], file_associations: &[String]) -> String {
    let mut mime_types = uri_schemes
        .iter()
        .map(|scheme| format!("x-scheme-handler/{scheme};"))
        .collect::<Vec<_>>();
    mime_types.extend(file_associations.iter().map(|mime| format!("{mime};")));
    format!(
        "[Desktop Entry]\nType=Application\nName={name}\nExec={name} %U\nTerminal=false\nMimeType={}\nCategories=Utility;\n",
        mime_types.join("")
    )
}

fn build_static_executable(
    generated: &str,
    output: &Path,
    mode: BuildMode,
    native_target: &NativeTargetOptions,
    native_package: &fluxc::project::NativePackageConfig,
) -> Result<(), CliError> {
    if let Some(parent) = output.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|error| {
            format!(
                "failed to create static package output directory '{}': {error}",
                parent.display()
            )
        })?;
    }
    build_native_configured(
        generated,
        output,
        mode,
        NativeInstrumentation::None,
        native_target,
        Some(native_package),
        true,
    )
    .map_err(|error| {
        CliError::Message(format!(
            "static package requires a target toolchain with static C runtime support: {error}"
        ))
    })
}

fn build_container_context(
    generated: &str,
    output: &Path,
    mode: BuildMode,
    native_target: &NativeTargetOptions,
    native_package: &fluxc::project::NativePackageConfig,
) -> Result<(), CliError> {
    fs::create_dir_all(output).map_err(|error| {
        format!(
            "failed to create container build context '{}': {error}",
            output.display()
        )
    })?;
    let binary = output.join("app");
    if let Err(error) = build_native_configured(
        generated,
        &binary,
        mode,
        NativeInstrumentation::None,
        native_target,
        Some(native_package),
        false,
    ) {
        let _ = fs::remove_dir_all(output);
        return Err(CliError::Message(error));
    }
    let containerfile = "FROM debian:stable-slim\nWORKDIR /app\nCOPY app /app/flux-app\nENTRYPOINT [\"/app/flux-app\"]\n";
    if let Err(error) = fs::write(output.join("Containerfile"), containerfile) {
        let _ = fs::remove_dir_all(output);
        return Err(CliError::Message(format!(
            "failed to write container build context: {error}"
        )));
    }
    Ok(())
}

fn build_systemd_bundle(
    service_name: &str,
    generated: &str,
    output: &Path,
    mode: BuildMode,
    native_target: &NativeTargetOptions,
    native_package: &fluxc::project::NativePackageConfig,
) -> Result<(), CliError> {
    if service_name.is_empty()
        || !service_name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
    {
        return Err(CliError::Message(
            "systemd service package names may contain only ASCII letters, digits, '.', '-', and '_'"
                .to_string(),
        ));
    }
    fs::create_dir_all(output).map_err(|error| {
        format!(
            "failed to create systemd service bundle '{}': {error}",
            output.display()
        )
    })?;
    let binary = output.join(service_name);
    if let Err(error) = build_native_configured(
        generated,
        &binary,
        mode,
        NativeInstrumentation::None,
        native_target,
        Some(native_package),
        false,
    ) {
        let _ = fs::remove_dir_all(output);
        return Err(CliError::Message(error));
    }
    let absolute_output = fs::canonicalize(output).map_err(|error| {
        CliError::Message(format!(
            "failed to resolve systemd service bundle '{}': {error}",
            output.display()
        ))
    })?;
    let absolute_binary = absolute_output.join(service_name);
    let quote = |path: &Path| {
        let escaped = path
            .to_string_lossy()
            .replace('\\', "\\\\")
            .replace('"', "\\\"");
        format!("\"{escaped}\"")
    };
    let unit = format!(
        "[Unit]\nDescription=Flux service {service_name}\nAfter=network.target\n\n[Service]\nType=simple\nWorkingDirectory={}\nExecStart={}\nRestart=on-failure\nRestartSec=1s\nKillSignal=SIGTERM\nTimeoutStopSec=30s\n\n[Install]\nWantedBy=default.target\n",
        quote(&absolute_output),
        quote(&absolute_binary),
    );
    if let Err(error) = fs::write(output.join(format!("{service_name}.service")), unit) {
        let _ = fs::remove_dir_all(output);
        return Err(CliError::Message(format!(
            "failed to write systemd service unit: {error}"
        )));
    }
    Ok(())
}

fn package_staging_dir() -> PathBuf {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    env::temp_dir().join(format!("flux-package-{}-{nonce}", std::process::id()))
}

fn package_artifact_name(
    name: &str,
    version: Option<&str>,
    target_triple: Option<&str>,
) -> Result<String, CliError> {
    if name.is_empty() || name == "." || name == ".." || name.contains('/') || name.contains('\\') {
        return Err(CliError::Message(
            "package name must be a safe filesystem name without path separators".to_string(),
        ));
    }
    let version = version.unwrap_or("unversioned");
    if version.is_empty()
        || version == "."
        || version == ".."
        || version.contains('/')
        || version.contains('\\')
    {
        return Err(CliError::Message(
            "package version must be safe for a package artifact name".to_string(),
        ));
    }
    let platform = target_triple
        .map(str::to_string)
        .unwrap_or_else(|| format!("{}-{}", env::consts::OS, env::consts::ARCH));
    Ok(format!("{name}-{version}-{platform}"))
}

fn create_project(target: &Path) -> Result<(), CliError> {
    if target.exists() {
        if !target.is_dir() {
            return Err(CliError::Message(format!(
                "cannot create project '{}': path is not a directory",
                target.display()
            )));
        }
        let mut entries = fs::read_dir(target)
            .map_err(|error| format!("failed to inspect '{}': {error}", target.display()))?;
        if entries.next().is_some() {
            return Err(CliError::Message(format!(
                "cannot create project '{}': directory is not empty",
                target.display()
            )));
        }
    }

    let src = target.join("src");
    let tests = target.join("tests");
    fs::create_dir_all(&src)
        .map_err(|error| format!("failed to create '{}': {error}", src.display()))?;
    fs::create_dir_all(&tests)
        .map_err(|error| format!("failed to create '{}': {error}", tests.display()))?;
    let package_name = project_name_from_path(target);
    let manifest = format!(
        "[package]\nformat_version = {}\nname = \"{package_name}\"\nversion = \"0.1.0\"\nentry = \"src/main.flux\"\n",
        fluxc::project::PACKAGE_FORMAT_VERSION
    );
    let main = "view App {\n    grid columns: 1fr\n    grid rows: auto auto\n    grid gap: 12\n    state clicked: bool = false\n\n    Text title at 1,1\n        text: \"Hello, Flux!\"\n        visible: !clicked\n\n    Button action at 2,1\n        text: \"Toggle\"\n        onPress: clicked => !clicked\n}\n\napp App\n";
    fs::write(target.join("flux.toml"), manifest)
        .map_err(|error| format!("failed to write project manifest: {error}"))?;
    fs::write(src.join("main.flux"), main)
        .map_err(|error| format!("failed to write project entry source: {error}"))?;
    fs::write(
        tests.join("smoke.flux"),
        "fn main() -> i64 {\n    return 0\n}\n",
    )
    .map_err(|error| format!("failed to write starter integration test: {error}"))?;
    Ok(())
}

fn project_name_from_path(target: &Path) -> String {
    let raw = target
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or("flux-app");
    let mut out = String::new();
    let mut last_dash = false;
    for ch in raw.chars() {
        let ch = if ch.is_ascii_alphanumeric() || ch == '_' {
            ch.to_ascii_lowercase()
        } else {
            '-'
        };
        if ch == '-' {
            if out.is_empty() || last_dash {
                continue;
            }
            last_dash = true;
        } else {
            last_dash = false;
        }
        out.push(ch);
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        "flux-app".to_string()
    } else {
        out
    }
}

fn run_tests_single(target: &Path, options: TestOptions) -> Result<(), CliError> {
    let tests = discover_test_targets(target)?;
    let package_target = (!target.is_file()
        || target.file_name().and_then(|value| value.to_str()) == Some("flux.toml"))
    .then_some(target);
    let native_package = native_package_config_for_target(target)?;
    let coverage_dir = options.coverage.then(coverage_data_dir);
    if let Some(directory) = &coverage_dir {
        command_first_line("llvm-profdata", &["--version"]).map_err(|message| {
            CliError::Message(format!(
                "Flux test coverage requires llvm-profdata: {message}"
            ))
        })?;
        command_first_line("llvm-cov", &["--version"]).map_err(|message| {
            CliError::Message(format!("Flux test coverage requires llvm-cov: {message}"))
        })?;
        if directory.exists() {
            fs::remove_dir_all(directory).map_err(|error| {
                format!(
                    "failed to clear coverage data '{}': {error}",
                    directory.display()
                )
            })?;
        }
        fs::create_dir_all(directory).map_err(|error| {
            format!(
                "failed to create coverage data '{}': {error}",
                directory.display()
            )
        })?;
    }

    let result = run_tests_inner(
        &tests,
        options,
        coverage_dir.as_deref(),
        package_target,
        native_package.as_ref(),
    );
    for index in 0..tests.len() {
        let _ = fs::remove_file(test_binary_path(index));
    }
    if let Some(directory) = &coverage_dir {
        let _ = fs::remove_dir_all(directory);
    }
    result
}

fn run_tests(target: &Path, options: TestOptions) -> Result<(), CliError> {
    let workspace_targets =
        fluxc::project::workspace_package_targets(target).map_err(|diagnostics| {
            diagnostics
                .into_iter()
                .map(|diagnostic| diagnostic.message)
                .collect::<Vec<_>>()
                .join("\n")
        })?;
    if workspace_targets.len() > 1 {
        for package in workspace_targets {
            fluxc::project::ensure_lockfile(&package, options.locked).map_err(|diagnostics| {
                diagnostics
                    .into_iter()
                    .map(|diagnostic| diagnostic.message)
                    .collect::<Vec<_>>()
                    .join("\n")
            })?;
            run_tests_single(&package, options)?;
        }
        return Ok(());
    }
    run_tests_single(target, options)
}

fn run_tests_inner(
    tests: &[PathBuf],
    options: TestOptions,
    coverage_dir: Option<&Path>,
    package_target: Option<&Path>,
    native_package: Option<&fluxc::project::NativePackageConfig>,
) -> Result<(), CliError> {
    let mut passed = 0usize;
    let mut binaries = Vec::new();
    let mut raw_profiles = Vec::new();
    let mut generated_sources = Vec::new();
    for (index, test) in tests.iter().enumerate() {
        let analysis = match package_target.map_or_else(
            || fluxc::project::analyze(test),
            |package| fluxc::project::analyze_package_test(package, test),
        ) {
            Ok(analysis) => analysis,
            Err(diagnostics) => {
                let (_, sources) = fluxc::project::check_with_sources(test);
                eprintln!("test {} ... FAILED", test.display());
                report_diagnostics(test, &diagnostics, &sources);
                return Err(CliError::Reported);
            }
        };
        let is_ui_test = analysis.program.application.is_some();
        if is_ui_test && !options.ui {
            return Err(CliError::Message(format!(
                "test '{}' declares an app; pass '--ui' to run native UI tests",
                test.display()
            )));
        }
        if is_ui_test && options.accessibility {
            audit_test_accessibility(test, &analysis.program)?;
        }
        let mut generated = match analysis.emit_c() {
            Ok(generated) => generated,
            Err(diagnostic) => {
                eprintln!("test {} ... FAILED", test.display());
                report_diagnostics(test, &[diagnostic], &analysis.sources);
                return Err(CliError::Reported);
            }
        };
        if options.deterministic_time {
            generated.insert_str(0, "#define FLUX_DETERMINISTIC_TEST_CLOCK 1\n");
        }
        let binary = test_binary_path(index);
        if options.coverage {
            build_native_instrumented(
                &generated,
                &binary,
                options.mode,
                NativeInstrumentation::Coverage,
                native_package,
            )?;
        } else {
            build_native(&generated, &binary, options.mode, native_package)?;
        }
        let raw_profile =
            coverage_dir.map(|directory| directory.join(format!("test-{index}.profraw")));
        let mut command = Command::new(&binary);
        if let Some(raw_profile) = &raw_profile {
            command.env("LLVM_PROFILE_FILE", raw_profile);
        }
        let status = if is_ui_test {
            let output = output_with_timeout(&mut command, Duration::from_secs(30))
                .map_err(|error| format!("failed to launch UI test binary '{}': {error}", binary.display()))?
                .ok_or_else(|| {
                    CliError::Message(format!(
                        "UI test '{}' timed out after 30 seconds; UI tests must terminate explicitly when their assertions finish",
                        test.display()
                    ))
                })?;
            if !output.stdout.is_empty() {
                print!("{}", String::from_utf8_lossy(&output.stdout));
            }
            if !output.stderr.is_empty() {
                eprint!("{}", String::from_utf8_lossy(&output.stderr));
            }
            output.status
        } else {
            command.status().map_err(|error| {
                format!(
                    "failed to launch test binary '{}': {error}",
                    binary.display()
                )
            })?
        };
        if !status.success() {
            eprintln!("test {} ... FAILED", test.display());
            return Err(CliError::Message(format!(
                "test '{}' exited with {}",
                test.display(),
                status
                    .code()
                    .map(|code| code.to_string())
                    .unwrap_or_else(|| "a signal".to_string())
            )));
        }
        if options.coverage {
            binaries.push(binary);
            generated_sources.push(generated);
            if let Some(raw_profile) = raw_profile {
                raw_profiles.push(raw_profile);
            }
        } else {
            let _ = fs::remove_file(&binary);
        }
        println!("test {} ... ok", test.display());
        passed += 1;
    }

    if let Some(directory) = coverage_dir {
        print_coverage_report(&binaries, &raw_profiles, &generated_sources, directory)?;
    }
    println!(
        "test result: ok. {passed} passed; 0 failed; mode {}{}",
        options.mode.name(),
        if options.coverage {
            "; coverage reported"
        } else {
            ""
        }
    );
    Ok(())
}

fn audit_test_accessibility(test: &Path, program: &fluxc::ast::Program) -> Result<(), CliError> {
    let mut failures = Vec::new();
    for view in &program.views {
        for element in &view.elements {
            let hidden = element.properties.iter().any(|property| {
                property.name == "accessibilityHidden"
                    && matches!(property.value.kind, fluxc::ast::ExprKind::Bool(true))
            });
            if hidden {
                continue;
            }
            let has_text = |name: &str| {
                element
                    .properties
                    .iter()
                    .find(|property| property.name == name)
                    .is_some_and(|property| match &property.value.kind {
                        fluxc::ast::ExprKind::Str(value) => !value.trim().is_empty(),
                        _ => true,
                    })
            };
            let has_accessible_name = has_text("accessibilityLabel")
                || match element.kind.as_str() {
                    "Image" => has_text("alt"),
                    "Button" | "Text" | "Header" => has_text("text"),
                    "Toggle" | "Radio" | "Nav" | "Chart" | "Content" => has_text("label"),
                    "Card" => has_text("title"),
                    _ => false,
                };
            let interactive = element.properties.iter().any(|property| {
                matches!(
                    property.name.as_str(),
                    "onTap"
                        | "onLongPress"
                        | "onContextMenu"
                        | "onContextMenuSelect"
                        | "onContextMenuItemSelect"
                        | "onAccessibilityAction"
                        | "onPress"
                        | "onChange"
                        | "onSubmit"
                        | "onSelect"
                )
            });
            let requires_name = interactive
                || matches!(
                    element.kind.as_str(),
                    "Image" | "Button" | "TextInput" | "Toggle" | "Radio"
                );
            if requires_name && !has_accessible_name {
                failures.push(format!(
                    "{}:{}: view '{}' element '{}' ({}) has no accessible name; add accessibilityLabel{}",
                    test.display(),
                    element.line,
                    view.name,
                    element.name,
                    element.kind,
                    if element.kind == "Image" { " or alt" } else { "" }
                ));
            }
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(CliError::Message(format!(
            "accessibility audit failed:\n{}",
            failures.join("\n")
        )))
    }
}

fn coverage_data_dir() -> PathBuf {
    env::temp_dir().join(format!("flux-coverage-{}", std::process::id()))
}

fn print_coverage_report(
    binaries: &[PathBuf],
    raw_profiles: &[PathBuf],
    generated_sources: &[String],
    directory: &Path,
) -> Result<(), CliError> {
    if binaries.is_empty() || raw_profiles.is_empty() {
        return Err(CliError::Message(
            "coverage requires at least one successfully executed Flux test".to_string(),
        ));
    }
    if binaries.len() != raw_profiles.len() || binaries.len() != generated_sources.len() {
        return Err(CliError::Message(
            "internal coverage artifact count mismatch".to_string(),
        ));
    }
    for profile in raw_profiles {
        if !profile.is_file() {
            return Err(CliError::Message(format!(
                "test coverage data '{}' was not produced",
                profile.display()
            )));
        }
    }
    let merged = directory.join("coverage.profdata");
    let mut merge = Command::new("llvm-profdata");
    merge.args(["merge", "-sparse", "-o"]).arg(&merged);
    for profile in raw_profiles {
        merge.arg(profile);
    }
    run_checked(&mut merge, "llvm-profdata merge")?;

    let generated_path = directory.join("<stdin>");
    let path_equivalence = format!(
        "--path-equivalence={COVERAGE_COMPILATION_DIR},{}",
        directory.display()
    );
    let mut source_lines: BTreeMap<PathBuf, BTreeMap<usize, bool>> = BTreeMap::new();
    for (binary, generated) in binaries.iter().zip(generated_sources) {
        fs::write(&generated_path, generated).map_err(|error| {
            format!(
                "failed to stage generated coverage source '{}': {error}",
                generated_path.display()
            )
        })?;
        let output = Command::new("llvm-cov")
            .arg("show")
            .arg(binary)
            .arg("-instr-profile")
            .arg(&merged)
            .arg("--show-line-counts-or-regions")
            .arg("--use-color=false")
            .arg(&path_equivalence)
            .output()
            .map_err(|error| format!("failed to launch llvm-cov: {error}"))?;
        if !output.status.success() {
            return Err(CliError::Message(format!(
                "llvm-cov failed:\n{}",
                String::from_utf8_lossy(&output.stderr)
            )));
        }
        let locations = coverage_source_locations(generated);
        collect_flux_coverage(
            &String::from_utf8_lossy(&output.stdout),
            &locations,
            &mut source_lines,
        );
    }
    let _ = fs::remove_file(&generated_path);

    if source_lines.is_empty() {
        return Err(CliError::Message(
            "coverage instrumentation produced no Flux source locations".to_string(),
        ));
    }
    print_flux_coverage_summary(&source_lines);
    Ok(())
}

fn coverage_source_locations(generated: &str) -> Vec<Option<(PathBuf, usize)>> {
    let mut locations = vec![None; generated.lines().count() + 1];
    let mut current: Option<(PathBuf, usize)> = None;
    for (index, line) in generated.lines().enumerate() {
        if let Some(rest) = line.strip_prefix("#line ") {
            if let Some((number, quoted_path)) = rest.split_once(' ')
                && let Ok(line_number) = number.parse::<usize>()
                && let Some(path) = quoted_path
                    .strip_prefix('"')
                    .and_then(|value| value.strip_suffix('"'))
            {
                current = Some((PathBuf::from(path), line_number));
                continue;
            }
        }
        if let Some((path, line_number)) = &mut current {
            if path.extension().and_then(|value| value.to_str()) == Some("flux") {
                locations[index + 1] = Some((path.clone(), *line_number));
            }
            *line_number += 1;
        }
    }
    locations
}

fn collect_flux_coverage(
    report: &str,
    locations: &[Option<(PathBuf, usize)>],
    source_lines: &mut BTreeMap<PathBuf, BTreeMap<usize, bool>>,
) {
    for line in report.lines() {
        let mut columns = line.splitn(3, '|');
        let Some(generated_line) = columns
            .next()
            .and_then(|value| value.trim().parse::<usize>().ok())
        else {
            continue;
        };
        let Some(count) = columns.next().map(str::trim) else {
            continue;
        };
        if count.is_empty() {
            continue;
        }
        let Some(Some((source_path, source_line))) = locations.get(generated_line) else {
            continue;
        };
        let covered = count.bytes().any(|value| matches!(value, b'1'..=b'9'));
        source_lines
            .entry(source_path.clone())
            .or_default()
            .entry(*source_line)
            .and_modify(|existing| *existing |= covered)
            .or_insert(covered);
    }
}

fn print_flux_coverage_summary(source_lines: &BTreeMap<PathBuf, BTreeMap<usize, bool>>) {
    let display_paths = source_lines
        .keys()
        .map(|path| {
            env::current_dir()
                .ok()
                .and_then(|cwd| path.strip_prefix(cwd).ok().map(Path::to_path_buf))
                .unwrap_or_else(|| path.clone())
        })
        .collect::<Vec<_>>();
    let width = display_paths
        .iter()
        .map(|path| path.display().to_string().len())
        .max()
        .unwrap_or(8)
        .max(8);
    println!("coverage: Flux source lines");
    println!(
        "{:<width$}  {:>8}  {:>8}  {:>8}",
        "Filename", "Lines", "Missed", "Cover%"
    );
    let mut total_lines = 0usize;
    let mut total_covered = 0usize;
    for ((_, lines), display_path) in source_lines.iter().zip(&display_paths) {
        let covered = lines.values().filter(|covered| **covered).count();
        let count = lines.len();
        total_lines += count;
        total_covered += covered;
        let percent = if count == 0 {
            100.0
        } else {
            covered as f64 * 100.0 / count as f64
        };
        println!(
            "{:<width$}  {:>8}  {:>8}  {:>7.2}",
            display_path.display(),
            count,
            count - covered,
            percent
        );
    }
    let total_percent = if total_lines == 0 {
        100.0
    } else {
        total_covered as f64 * 100.0 / total_lines as f64
    };
    println!(
        "{:<width$}  {:>8}  {:>8}  {:>7.2}",
        "TOTAL",
        total_lines,
        total_lines - total_covered,
        total_percent
    );
}

fn discover_test_targets(target: &Path) -> Result<Vec<PathBuf>, CliError> {
    if target.extension().and_then(|value| value.to_str()) == Some("flux") && target.is_file() {
        return Ok(vec![fs::canonicalize(target).map_err(|error| {
            format!("failed to resolve test '{}': {error}", target.display())
        })?]);
    }
    let root = if target.is_dir() {
        fs::canonicalize(target)
            .map_err(|error| format!("failed to resolve package '{}': {error}", target.display()))?
    } else if target.file_name().and_then(|value| value.to_str()) == Some("flux.toml") {
        fs::canonicalize(target)
            .map_err(|error| format!("failed to resolve manifest '{}': {error}", target.display()))?
            .parent()
            .expect("canonical manifest has a parent")
            .to_path_buf()
    } else {
        return Err(CliError::Message(
            "test target must be a .flux file, package directory, or flux.toml".to_string(),
        ));
    };
    let tests_dir = root.join("tests");
    let entries = fs::read_dir(&tests_dir).map_err(|error| {
        format!(
            "failed to discover Flux tests in '{}': {error}",
            tests_dir.display()
        )
    })?;
    let mut tests = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_file() && path.extension().and_then(|value| value.to_str()) == Some("flux")
        })
        .collect::<Vec<_>>();
    tests.sort();
    if tests.is_empty() {
        return Err(CliError::Message(format!(
            "no .flux integration tests found in '{}'",
            tests_dir.display()
        )));
    }
    Ok(tests)
}

fn test_binary_path(index: usize) -> PathBuf {
    let suffix = if cfg!(windows) { ".exe" } else { "" };
    env::temp_dir().join(format!("flux-test-{}-{index}{suffix}", std::process::id()))
}

fn debug_options(args: &[String]) -> Result<DebugOptions, String> {
    let Some(target) = args.first() else {
        return Err(
            "debug syntax is 'debug <file.flux|package-dir|flux.toml> [--break <file:line|function>] [--run]'"
                .to_string(),
        );
    };
    if target.starts_with('-') {
        return Err("debug requires a Flux source or package target before options".to_string());
    }

    let mut breakpoints = Vec::new();
    let mut run_immediately = false;
    let mut index = 1usize;
    while index < args.len() {
        match args[index].as_str() {
            "--break" | "-b" => {
                let Some(value) = args.get(index + 1) else {
                    return Err("'--break' requires a Flux file:line or function name".to_string());
                };
                if value.is_empty() || value.starts_with('-') {
                    return Err("'--break' requires a Flux file:line or function name".to_string());
                }
                breakpoints.push(value.clone());
                index += 2;
            }
            "--run" => {
                if run_immediately {
                    return Err("'--run' may only be supplied once".to_string());
                }
                run_immediately = true;
                index += 1;
            }
            flag => {
                return Err(format!(
                    "unknown debug option '{flag}'; expected '--break <file:line|function>' or '--run'"
                ));
            }
        }
    }

    Ok(DebugOptions {
        target: PathBuf::from(target),
        breakpoints,
        run_immediately,
    })
}

fn debug_target(options: &DebugOptions) -> Result<(), CliError> {
    command_first_line("gdb", &["--version"])
        .map_err(|message| CliError::Message(format!("Flux debugger requires GDB: {message}")))?;

    let sources = validate_project(&options.target)?;
    let generated = match fluxc::project::compile_to_c(&options.target) {
        Ok(generated) => generated,
        Err(diagnostic) => {
            report_diagnostics(&options.target, &[diagnostic], &sources);
            return Err(CliError::Reported);
        }
    };
    let binary = debug_binary_path();
    let native_package = native_package_config_for_target(&options.target)?;
    build_native(
        &generated,
        &binary,
        BuildMode::Debug,
        native_package.as_ref(),
    )?;
    let support = debug_support_path();
    if let Err(error) = fs::write(&support, FLUX_GDB_SUPPORT) {
        let _ = fs::remove_file(&binary);
        return Err(CliError::Message(format!(
            "failed to prepare Flux debugger support '{}': {error}",
            support.display()
        )));
    }

    let mut command = Command::new("gdb");
    command.arg("--quiet").arg("-x").arg(&support);
    for breakpoint in &options.breakpoints {
        command.arg("-ex").arg(format!("break {breakpoint}"));
    }
    if options.run_immediately {
        command.arg("-ex").arg("run");
    }
    command.arg(&binary);
    command
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());

    eprintln!("debug: built native debug binary; Flux source paths and lines are available to GDB");
    if !options.run_immediately {
        eprintln!("debug: use 'run', 'break file.flux:line', 'next', 'step', and 'bt' normally");
    }
    let status = command
        .status()
        .map_err(|error| format!("failed to launch GDB: {error}"));
    let _ = fs::remove_file(&binary);
    let _ = fs::remove_file(&support);
    let status = status?;
    if status.success() {
        Ok(())
    } else {
        Err(CliError::Message(format!(
            "GDB exited with status {}",
            status
                .code()
                .map_or_else(|| "signal".to_string(), |code| code.to_string())
        )))
    }
}

fn symbolize_options(args: &[String]) -> Result<SymbolizeOptions, String> {
    let Some(binary) = args.first() else {
        return Err(
            "symbolize syntax is 'symbolize <native-binary> <address> [address ...]'".to_string(),
        );
    };
    if binary.starts_with('-') || args.len() < 2 {
        return Err(
            "symbolize syntax is 'symbolize <native-binary> <address> [address ...]'".to_string(),
        );
    }
    let mut addresses = Vec::with_capacity(args.len() - 1);
    for address in &args[1..] {
        let normalized = address.strip_prefix("0x").unwrap_or(address);
        if normalized.is_empty() || !normalized.chars().all(|ch| ch.is_ascii_hexdigit()) {
            return Err(format!(
                "invalid native address '{address}'; expected hexadecimal such as 0x401234"
            ));
        }
        addresses.push(normalized.to_ascii_lowercase());
    }
    Ok(SymbolizeOptions {
        binary: PathBuf::from(binary),
        addresses,
    })
}

fn symbolize_binary(options: &SymbolizeOptions) -> Result<(), CliError> {
    if !options.binary.is_file() {
        return Err(CliError::Message(format!(
            "symbolization input '{}' is not a native binary file",
            options.binary.display()
        )));
    }
    command_first_line("addr2line", &["--version"]).map_err(|message| {
        CliError::Message(format!(
            "Flux crash symbolization requires addr2line: {message}"
        ))
    })?;

    let mut command = Command::new("addr2line");
    command.args(["-f", "-e"]).arg(&options.binary);
    for address in &options.addresses {
        command.arg(format!("0x{address}"));
    }
    let output = command
        .output()
        .map_err(|error| format!("failed to launch addr2line: {error}"))?;
    if !output.status.success() {
        return Err(CliError::Message(format!(
            "addr2line failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    let lines = String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::to_string)
        .collect::<Vec<_>>();
    if lines.len() < options.addresses.len() * 2 {
        return Err(CliError::Message(
            "addr2line returned incomplete symbolization output".to_string(),
        ));
    }
    for (index, address) in options.addresses.iter().enumerate() {
        let function = display_flux_symbol(lines[index * 2].trim());
        let location = lines[index * 2 + 1].trim();
        println!("0x{address}  {function}  {location}");
    }
    Ok(())
}

fn split_symbols_options(args: &[String]) -> Result<SplitSymbolsOptions, String> {
    let Some(binary) = args.first() else {
        return Err(
            "symbols split syntax is 'symbols split <native-binary> [-o directory]'".to_string(),
        );
    };
    if binary.starts_with('-') {
        return Err("symbols split requires a native binary before options".to_string());
    }
    let mut output_directory = None;
    let mut index = 1usize;
    while index < args.len() {
        match args[index].as_str() {
            "-o" => {
                if output_directory.is_some() {
                    return Err("symbol output directory may only be specified once".to_string());
                }
                let Some(value) = args.get(index + 1) else {
                    return Err("'-o' requires an output directory".to_string());
                };
                if value.is_empty() || value.starts_with('-') {
                    return Err("'-o' requires an output directory".to_string());
                }
                output_directory = Some(PathBuf::from(value));
                index += 2;
            }
            flag => {
                return Err(format!(
                    "unknown symbols split option '{flag}'; expected '-o <directory>'"
                ));
            }
        }
    }
    Ok(SplitSymbolsOptions {
        binary: PathBuf::from(binary),
        output_directory,
    })
}

fn obfuscate_symbols_options(args: &[String]) -> Result<ObfuscateSymbolsOptions, String> {
    let Some(binary) = args.first() else {
        return Err(
            "symbols obfuscate syntax is 'symbols obfuscate <native-binary> [-o binary]'"
                .to_string(),
        );
    };
    if binary.starts_with('-') {
        return Err("symbols obfuscate requires a native binary before options".to_string());
    }
    let mut output = None;
    let mut index = 1usize;
    while index < args.len() {
        match args[index].as_str() {
            "-o" => {
                if output.is_some() {
                    return Err("obfuscated output may only be specified once".to_string());
                }
                let Some(value) = args.get(index + 1) else {
                    return Err("'-o' requires an output binary".to_string());
                };
                if value.is_empty() || value.starts_with('-') {
                    return Err("'-o' requires an output binary".to_string());
                }
                output = Some(PathBuf::from(value));
                index += 2;
            }
            flag => {
                return Err(format!(
                    "unknown symbols obfuscate option '{flag}'; expected '-o <binary>'"
                ));
            }
        }
    }
    Ok(ObfuscateSymbolsOptions {
        binary: PathBuf::from(binary),
        output,
    })
}

fn obfuscate_native_symbols(options: &ObfuscateSymbolsOptions) -> Result<(), CliError> {
    if !cfg!(target_os = "linux") {
        return Err(CliError::Message(
            "bootstrap symbol obfuscation currently supports Linux ELF binaries".to_string(),
        ));
    }
    if !options.binary.is_file() {
        return Err(CliError::Message(format!(
            "obfuscation input '{}' is not a native binary file",
            options.binary.display()
        )));
    }
    command_first_line("objcopy", &["--version"]).map_err(|message| {
        CliError::Message(format!(
            "Flux symbol obfuscation requires objcopy: {message}"
        ))
    })?;
    let file_name = options
        .binary
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .ok_or_else(|| {
            CliError::Message("native binary must have a filesystem name".to_string())
        })?;
    let output = options.output.clone().unwrap_or_else(|| {
        options
            .binary
            .with_file_name(format!("{file_name}.obfuscated"))
    });
    if output == options.binary {
        return Err(CliError::Message(
            "obfuscated output must differ from the input binary so diagnostic symbols are not destroyed"
                .to_string(),
        ));
    }
    if output.exists() {
        return Err(CliError::Message(format!(
            "obfuscated output '{}' already exists; remove it or choose another path with -o",
            output.display()
        )));
    }
    if let Some(parent) = output.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|error| {
            CliError::Message(format!(
                "failed to create obfuscated output directory '{}': {error}",
                parent.display()
            ))
        })?;
    }
    run_checked(
        Command::new("objcopy")
            .arg("--strip-unneeded")
            .arg(&options.binary)
            .arg(&output),
        "native symbol obfuscation",
    )?;
    println!("obfuscated: {}", output.display());
    Ok(())
}

fn split_debug_symbols(options: &SplitSymbolsOptions) -> Result<(), CliError> {
    if !cfg!(target_os = "linux") {
        return Err(CliError::Message(
            "bootstrap debug-symbol separation currently supports Linux ELF binaries".to_string(),
        ));
    }
    if !options.binary.is_file() {
        return Err(CliError::Message(format!(
            "debug-symbol input '{}' is not a native binary file",
            options.binary.display()
        )));
    }
    command_first_line("objcopy", &["--version"]).map_err(|message| {
        CliError::Message(format!(
            "Flux debug-symbol separation requires objcopy: {message}"
        ))
    })?;
    let file_name = options
        .binary
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .ok_or_else(|| {
            CliError::Message("native binary must have a filesystem name".to_string())
        })?;
    let output_directory = options.output_directory.clone().unwrap_or_else(|| {
        options
            .binary
            .with_file_name(format!("{file_name}.symbols"))
    });
    if output_directory.exists() {
        return Err(CliError::Message(format!(
            "symbol output '{}' already exists; remove it or choose another path with -o",
            output_directory.display()
        )));
    }
    fs::create_dir_all(&output_directory).map_err(|error| {
        CliError::Message(format!(
            "failed to create symbol output '{}': {error}",
            output_directory.display()
        ))
    })?;
    let symbols = output_directory.join(format!("{file_name}.debug"));
    let stripped = output_directory.join(file_name);
    let result = (|| -> Result<(), CliError> {
        run_checked(
            Command::new("objcopy")
                .arg("--only-keep-debug")
                .arg(&options.binary)
                .arg(&symbols),
            "debug-symbol extraction",
        )?;
        run_checked(
            Command::new("objcopy")
                .arg("--strip-debug")
                .arg(&options.binary)
                .arg(&stripped),
            "debug-symbol stripping",
        )?;
        run_checked(
            Command::new("objcopy")
                .arg(format!("--add-gnu-debuglink={}", symbols.display()))
                .arg(&stripped),
            "debug-symbol link",
        )?;
        Ok(())
    })();
    if let Err(error) = result {
        let _ = fs::remove_dir_all(&output_directory);
        return Err(error);
    }
    println!("stripped: {}", stripped.display());
    println!("symbols: {}", symbols.display());
    Ok(())
}

fn display_flux_symbol(symbol: &str) -> &str {
    symbol.strip_prefix("flux__fn_").unwrap_or(symbol)
}

fn debug_binary_path() -> PathBuf {
    let suffix = if cfg!(windows) { ".exe" } else { "" };
    env::temp_dir().join(format!("flux-debug-{}{suffix}", std::process::id()))
}

fn debug_support_path() -> PathBuf {
    env::temp_dir().join(format!("flux-gdb-{}.py", std::process::id()))
}

fn profile_cpu_target(target: &Path) -> Result<(), CliError> {
    command_first_line("gprof", &["--version"]).map_err(|message| {
        CliError::Message(format!("Flux CPU profiling requires gprof: {message}"))
    })?;

    let sources = validate_project(target)?;
    let generated = match fluxc::project::compile_to_c(target) {
        Ok(generated) => generated,
        Err(diagnostic) => {
            report_diagnostics(target, &[diagnostic], &sources);
            return Err(CliError::Reported);
        }
    };
    let binary = profile_binary_path();
    let native_package = native_package_config_for_target(target)?;
    let data_dir = profile_data_dir();
    if data_dir.exists() {
        fs::remove_dir_all(&data_dir).map_err(|error| {
            format!(
                "failed to clear profiling data '{}': {error}",
                data_dir.display()
            )
        })?;
    }
    fs::create_dir_all(&data_dir).map_err(|error| {
        format!(
            "failed to create profiling data '{}': {error}",
            data_dir.display()
        )
    })?;
    build_native_instrumented(
        &generated,
        &binary,
        BuildMode::Profile,
        NativeInstrumentation::Gprof,
        native_package.as_ref(),
    )?;

    eprintln!("profile: running instrumented native binary");
    let run_status = Command::new(&binary)
        .env("GMON_OUT_PREFIX", data_dir.join("gmon"))
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .map_err(|error| {
            format!(
                "failed to launch profiled binary '{}': {error}",
                binary.display()
            )
        });

    let data_files = profile_data_files(&data_dir)?;
    let report_status = if data_files.is_empty() {
        Err(CliError::Message(
            "profiled process produced no gprof data; the process may have terminated before profiling data could be flushed"
                .to_string(),
        ))
    } else {
        eprintln!("profile: CPU report");
        let mut command = Command::new("gprof");
        command.args(["-b", "-l"]).arg(&binary);
        for data_file in &data_files {
            command.arg(data_file);
        }
        let output = command
            .output()
            .map_err(|error| format!("failed to launch gprof: {error}"))?;
        if output.status.success() {
            let report = String::from_utf8_lossy(&output.stdout);
            let report = symbolize_profile_report(&binary, &report);
            print!("{report}");
            io::stdout()
                .flush()
                .map_err(|error| format!("failed to flush profiler report: {error}"))?;
            Ok(())
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr);
            Err(CliError::Message(format!(
                "gprof exited with status {}: {}",
                output
                    .status
                    .code()
                    .map_or_else(|| "signal".to_string(), |code| code.to_string()),
                stderr.trim()
            )))
        }
    };

    let _ = fs::remove_file(&binary);
    let _ = fs::remove_dir_all(&data_dir);
    let run_status = run_status?;
    report_status?;
    if run_status.success() {
        Ok(())
    } else {
        Err(CliError::Message(format!(
            "profiled program exited with status {}",
            run_status
                .code()
                .map_or_else(|| "signal".to_string(), |code| code.to_string())
        )))
    }
}

fn profile_allocation_target(target: &Path) -> Result<(), CliError> {
    command_first_line("memusage", &["--version"]).map_err(|message| {
        CliError::Message(format!(
            "Flux allocation profiling requires glibc memusage: {message}"
        ))
    })?;

    let sources = validate_project(target)?;
    let generated = match fluxc::project::compile_to_c(target) {
        Ok(generated) => generated,
        Err(diagnostic) => {
            report_diagnostics(target, &[diagnostic], &sources);
            return Err(CliError::Reported);
        }
    };
    let binary = profile_binary_path();
    let native_package = native_package_config_for_target(target)?;
    build_native_instrumented(
        &generated,
        &binary,
        BuildMode::Profile,
        NativeInstrumentation::None,
        native_package.as_ref(),
    )?;

    eprintln!("profile: running native binary under glibc memusage");
    let run_status = Command::new("memusage")
        .arg(&binary)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .map_err(|error| format!("failed to launch glibc memusage: {error}"));

    let _ = fs::remove_file(&binary);
    let run_status = run_status?;
    if run_status.success() {
        Ok(())
    } else {
        Err(CliError::Message(format!(
            "profiled program exited with status {}",
            run_status
                .code()
                .map_or_else(|| "signal".to_string(), |code| code.to_string())
        )))
    }
}

fn profile_leak_target(target: &Path) -> Result<(), CliError> {
    let sources = validate_project(target)?;
    let generated = match fluxc::project::compile_to_c(target) {
        Ok(generated) => generated,
        Err(diagnostic) => {
            report_diagnostics(target, &[diagnostic], &sources);
            return Err(CliError::Reported);
        }
    };
    let binary = profile_binary_path();
    let native_package = native_package_config_for_target(target)?;
    build_native_instrumented(
        &generated,
        &binary,
        BuildMode::Profile,
        NativeInstrumentation::AddressSanitizer,
        native_package.as_ref(),
    )
    .map_err(|message| {
        format!("Flux leak profiling requires Clang AddressSanitizer support: {message}")
    })?;

    eprintln!("profile: running native binary under AddressSanitizer leak detection");
    let run_status = Command::new(&binary)
        .env(
            "ASAN_OPTIONS",
            "detect_leaks=1:exitcode=86:symbolize=1:abort_on_error=0",
        )
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .map_err(|error| format!("failed to launch AddressSanitizer profile: {error}"));

    let _ = fs::remove_file(&binary);
    let run_status = run_status?;
    if run_status.success() {
        Ok(())
    } else if run_status.code() == Some(86) {
        Err(CliError::Message(
            "AddressSanitizer reported a memory error or leak; see the profile above".to_string(),
        ))
    } else {
        Err(CliError::Message(format!(
            "profiled program exited with status {}",
            run_status
                .code()
                .map_or_else(|| "signal".to_string(), |code| code.to_string())
        )))
    }
}

fn profile_sampling_target(target: &Path) -> Result<(), CliError> {
    command_first_line("perf", &["--version"]).map_err(|message| {
        CliError::Message(format!(
            "Flux sampling profiling requires Linux perf: {message}"
        ))
    })?;

    let sources = validate_project(target)?;
    let generated = match fluxc::project::compile_to_c(target) {
        Ok(generated) => generated,
        Err(diagnostic) => {
            report_diagnostics(target, &[diagnostic], &sources);
            return Err(CliError::Reported);
        }
    };
    let binary = profile_binary_path();
    let native_package = native_package_config_for_target(target)?;
    let data = profile_sampling_data_path();
    let _ = fs::remove_file(&data);
    build_native_instrumented(
        &generated,
        &binary,
        BuildMode::Profile,
        NativeInstrumentation::None,
        native_package.as_ref(),
    )?;

    eprintln!("profile: sampling optimized native binary with Linux perf");
    let run_status = Command::new("perf")
        .args(["record", "--call-graph", "dwarf", "-o"])
        .arg(&data)
        .arg("--")
        .arg(&binary)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .map_err(|error| format!("failed to launch Linux perf: {error}"));

    let report_result = if data.is_file() {
        eprintln!("profile: sampling report");
        match Command::new("perf")
            .args(["report", "--stdio", "-i"])
            .arg(&data)
            .output()
        {
            Ok(output) if output.status.success() => {
                let report = String::from_utf8_lossy(&output.stdout);
                print!("{}", demangle_profile_symbols(&report));
                io::stdout().flush().map_err(|error| {
                    CliError::Message(format!("failed to flush profiler report: {error}"))
                })
            }
            Ok(output) => {
                let stderr = String::from_utf8_lossy(&output.stderr);
                Err(CliError::Message(format!(
                    "perf report exited with status {}: {}",
                    output
                        .status
                        .code()
                        .map_or_else(|| "signal".to_string(), |code| code.to_string()),
                    stderr.trim()
                )))
            }
            Err(error) => Err(CliError::Message(format!(
                "failed to launch perf report: {error}"
            ))),
        }
    } else {
        Err(CliError::Message(
            "sampling profiler produced no perf.data; check perf_event permissions and kernel.perf_event_paranoid"
                .to_string(),
        ))
    };

    let _ = fs::remove_file(&binary);
    let _ = fs::remove_file(&data);
    let run_status = run_status?;
    report_result?;
    if run_status.success() {
        Ok(())
    } else {
        Err(CliError::Message(format!(
            "profiled program exited with status {}",
            run_status
                .code()
                .map_or_else(|| "signal".to_string(), |code| code.to_string())
        )))
    }
}

fn profile_ui_inspector_target(target: &Path) -> Result<(), CliError> {
    let sources = validate_project(target)?;
    let analysis = match fluxc::project::analyze(target) {
        Ok(analysis) => analysis,
        Err(diagnostics) => {
            report_diagnostics(target, &diagnostics, &sources);
            return Err(CliError::Reported);
        }
    };
    let Some(application) = analysis.program.application.as_ref() else {
        return Err(CliError::Message(
            "UI inspection requires an app target with a root view".to_string(),
        ));
    };
    let view = analysis
        .program
        .views
        .iter()
        .find(|view| view.name == application.view_name)
        .ok_or_else(|| {
            CliError::Message("app root view is unavailable for UI inspection".to_string())
        })?;

    eprintln!("profile: UI inspector (declarative Flux controls; no native widget objects)");
    println!(
        "view\t{}\tstates={}\tderived={}\telements={}",
        view.name,
        view.states.len(),
        view.derived.len(),
        view.elements.len()
    );
    for state in &view.states {
        println!("state\t{}\tline={}", state.name, state.line);
    }
    for derived in &view.derived {
        println!("derived\t{}\tline={}", derived.name, derived.line);
    }
    for element in &view.elements {
        let properties = element
            .properties
            .iter()
            .map(|property| property.name.as_str())
            .collect::<Vec<_>>()
            .join(",");
        println!(
            "element\t{}\t{}\trow={}\tcolumn={}\trowSpan={}\tcolumnSpan={}\tline={}\tproperties={}",
            element.name,
            element.kind,
            element.row,
            element.column,
            element.row_span,
            element.column_span,
            element.line,
            properties
        );
    }
    io::stdout()
        .flush()
        .map_err(|error| CliError::Message(format!("failed to flush UI inspector report: {error}")))
}

fn profile_timeline_target(target: &Path, performance_overlay: bool) -> Result<(), CliError> {
    let sources = validate_project(target)?;
    let generated = match fluxc::project::compile_to_c(target) {
        Ok(generated) => generated,
        Err(diagnostic) => {
            report_diagnostics(target, &[diagnostic], &sources);
            return Err(CliError::Reported);
        }
    };
    let binary = profile_binary_path();
    let timeline = profile_timeline_data_path();
    let _ = fs::remove_file(&timeline);
    let native_package = native_package_config_for_target(target)?;
    build_native_instrumented(
        &generated,
        &binary,
        BuildMode::Profile,
        NativeInstrumentation::Timeline,
        native_package.as_ref(),
    )?;

    if performance_overlay {
        eprintln!("profile: recording timeline with native performance overlay");
    } else {
        eprintln!("profile: recording task/frame/layout/network timeline");
    }
    let mut command = Command::new(&binary);
    command.env("FLUX_TIMELINE_FILE", &timeline);
    if performance_overlay {
        command.env("FLUX_PERF_OVERLAY", "1");
    }
    let run_status = command
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .map_err(|error| {
            format!(
                "failed to launch timeline-profiled binary '{}': {error}",
                binary.display()
            )
        });

    let report = if timeline.is_file() {
        fs::read_to_string(&timeline).map_err(|error| {
            format!(
                "failed to read timeline profile '{}': {error}",
                timeline.display()
            )
        })?
    } else {
        String::new()
    };
    if report.is_empty() {
        eprintln!("profile: timeline contained no task/frame/layout/network events");
    } else {
        eprintln!("profile: timeline report (monotonic_us\tcategory\tname\tphase\tvalue)");
        print!("{report}");
        if performance_overlay {
            print!("{}", performance_overlay_summary(&report));
        }
        io::stdout()
            .flush()
            .map_err(|error| format!("failed to flush timeline report: {error}"))?;
    }

    let _ = fs::remove_file(&binary);
    let _ = fs::remove_file(&timeline);
    let run_status = run_status?;
    if run_status.success() {
        Ok(())
    } else {
        Err(CliError::Message(format!(
            "profiled program exited with status {}",
            run_status
                .code()
                .map_or_else(|| "signal".to_string(), |code| code.to_string())
        )))
    }
}

fn performance_overlay_summary(report: &str) -> String {
    let mut active = HashMap::<(String, String), Vec<i64>>::new();
    let mut durations = HashMap::<String, Vec<i64>>::new();
    for line in report.lines() {
        let mut fields = line.split('\t');
        let Some(timestamp) = fields.next().and_then(|value| value.parse::<i64>().ok()) else {
            continue;
        };
        let (Some(category), Some(name), Some(phase)) =
            (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        if category != "frame" && category != "layout" {
            continue;
        }
        let key = (category.to_string(), name.to_string());
        match phase {
            "begin" => active.entry(key).or_default().push(timestamp),
            "end" => {
                let Some(start) = active.get_mut(&key).and_then(Vec::pop) else {
                    continue;
                };
                if timestamp >= start {
                    durations
                        .entry(category.to_string())
                        .or_default()
                        .push(timestamp - start);
                }
            }
            _ => {}
        }
    }

    let mut summary = String::from("performance-overlay\n");
    for category in ["frame", "layout"] {
        let values = durations.get(category).map(Vec::as_slice).unwrap_or(&[]);
        let total = values.iter().copied().sum::<i64>();
        let maximum = values.iter().copied().max().unwrap_or(0);
        let average = if values.is_empty() {
            0
        } else {
            total / i64::try_from(values.len()).unwrap_or(i64::MAX)
        };
        summary.push_str(&format!(
            "{category}\tcount={}\tavg_us={average}\tmax_us={maximum}\n",
            values.len()
        ));
    }
    summary
}

fn profile_binary_path() -> PathBuf {
    let suffix = if cfg!(windows) { ".exe" } else { "" };
    env::temp_dir().join(format!("flux-profile-{}{suffix}", std::process::id()))
}

fn profile_sampling_data_path() -> PathBuf {
    env::temp_dir().join(format!("flux-perf-{}.data", std::process::id()))
}

fn profile_timeline_data_path() -> PathBuf {
    env::temp_dir().join(format!("flux-timeline-{}.tsv", std::process::id()))
}

fn profile_data_dir() -> PathBuf {
    env::temp_dir().join(format!("flux-profile-data-{}", std::process::id()))
}

fn profile_data_files(directory: &Path) -> Result<Vec<PathBuf>, CliError> {
    let mut files = fs::read_dir(directory)
        .map_err(|error| {
            format!(
                "failed to read profiling data '{}': {error}",
                directory.display()
            )
        })?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_file()
                && path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name == "gmon.out" || name.starts_with("gmon."))
        })
        .collect::<Vec<_>>();
    files.sort();
    Ok(files)
}

fn symbolize_profile_report(binary: &Path, report: &str) -> String {
    let addresses = profile_report_addresses(report);
    let locations = resolve_profile_addresses(binary, &addresses);
    let mut out = report.to_string();
    for (address, location) in addresses.iter().zip(locations) {
        let Some(location) = location else {
            continue;
        };
        let marker = format!(" @ {address}");
        let mut search_start = 0usize;
        while let Some(relative) = out[search_start..].find(&marker) {
            let marker_start = search_start + relative;
            let Some(open_start) = out[..marker_start].rfind('(') else {
                search_start = marker_start + marker.len();
                continue;
            };
            let location_start = open_start + 1;
            if out[location_start..marker_start].contains('\n') {
                search_start = marker_start + marker.len();
                continue;
            }
            out.replace_range(location_start..marker_start, &location);
            search_start = location_start + location.len() + marker.len();
        }
    }
    demangle_profile_symbols(&out)
}

fn profile_report_addresses(report: &str) -> Vec<String> {
    let mut addresses = Vec::new();
    let mut rest = report;
    while let Some(index) = rest.find(" @ ") {
        rest = &rest[index + 3..];
        let address = rest
            .chars()
            .take_while(|ch| ch.is_ascii_hexdigit())
            .collect::<String>();
        if !address.is_empty() && !addresses.contains(&address) {
            addresses.push(address);
        }
    }
    addresses
}

fn resolve_profile_addresses(binary: &Path, addresses: &[String]) -> Vec<Option<String>> {
    if addresses.is_empty() {
        return Vec::new();
    }
    let mut command = Command::new("addr2line");
    command.arg("-e").arg(binary);
    for address in addresses {
        command.arg(format!("0x{address}"));
    }
    let Ok(output) = command.output() else {
        return vec![None; addresses.len()];
    };
    if !output.status.success() {
        return vec![None; addresses.len()];
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut locations = text
        .lines()
        .map(|line| {
            let location = line.trim();
            (!location.is_empty()
                && location != "??:0"
                && location != "??:?"
                && location.contains(".flux:"))
            .then(|| location.to_string())
        })
        .collect::<Vec<_>>();
    locations.resize(addresses.len(), None);
    locations.truncate(addresses.len());
    locations
}

fn demangle_profile_symbols(report: &str) -> String {
    let mut out = String::with_capacity(report.len());
    let mut rest = report;
    while let Some(index) = rest.find("flux__fn_") {
        out.push_str(&rest[..index]);
        rest = &rest[index + "flux__fn_".len()..];
        let name_len = rest
            .chars()
            .take_while(|ch| ch.is_ascii_alphanumeric() || *ch == '_')
            .map(char::len_utf8)
            .sum::<usize>();
        if name_len == 0 {
            out.push_str("flux__fn_");
            continue;
        }
        out.push_str(&rest[..name_len]);
        rest = &rest[name_len..];
    }
    out.push_str(rest);
    out
}

fn run_development(target: &Path, mode: BuildMode) -> Result<(), CliError> {
    let reload_state_path = development_reload_state_path(target);
    let hot_reload_patch_path = development_hot_reload_patch_path(target);
    let _ = fs::remove_file(&reload_state_path);
    let _ = fs::remove_file(&hot_reload_patch_path);
    let (quit_tx, quit_rx) = mpsc::channel();
    if io::stdin().is_terminal() {
        thread::spawn(move || {
            let mut line = String::new();
            while io::stdin().read_line(&mut line).is_ok() {
                if line.trim().eq_ignore_ascii_case("q") {
                    let _ = quit_tx.send(());
                    break;
                }
                line.clear();
            }
        });
    }
    let mut generation = 0usize;
    let mut analysis_cache = fluxc::project::ProjectAnalysisCache::default();
    write_development_status(
        target,
        "starting",
        generation,
        mode,
        "building initial process",
    );
    let (
        mut child,
        mut binary,
        mut watch_paths,
        mut development_abi,
        mut running_analysis,
        mut running_generated,
    ) = match start_development_build(target, generation, mode, &mut analysis_cache) {
        Ok(started) => started,
        Err(error) => {
            write_development_status(
                target,
                "compile_error",
                generation,
                mode,
                "initial build failed",
            );
            return Err(error);
        }
    };
    let mut fingerprints = watch_fingerprints(&watch_paths);
    write_development_status(
        target,
        "running",
        generation,
        mode,
        "development process started",
    );
    let mut status_state = "running";
    let mut last_analysis_outcome = None;
    let mut last_codegen_outcome = None;
    let mut last_reload_timing = None;
    eprintln!(
        "run: started ({}) • watching {} source file{} • press q then Enter to quit",
        mode.name(),
        watch_paths.len(),
        if watch_paths.len() == 1 { "" } else { "s" }
    );

    loop {
        if quit_rx.try_recv().is_ok() {
            stop_child(&mut child);
            let _ = fs::remove_file(&reload_state_path);
            let _ = fs::remove_file(&hot_reload_patch_path);
            eprintln!("run: stopped");
            return Ok(());
        }
        if child
            .as_mut()
            .is_some_and(|process| process.try_wait().ok().flatten().is_some())
        {
            child = None;
            if status_state != "compile_error" {
                write_development_status_with_build(
                    target,
                    "exited",
                    generation,
                    mode,
                    "application exited; waiting for source changes",
                    last_analysis_outcome,
                    last_codegen_outcome,
                    last_reload_timing,
                );
                status_state = "exited";
            }
            eprintln!("run: app exited; waiting for source changes");
        }
        thread::sleep(Duration::from_millis(75));
        let current = watch_fingerprints(&watch_paths);
        if current == fingerprints {
            continue;
        }

        let next_fingerprints = debounce_changes(&watch_paths, current);
        let changed_paths = watch_paths
            .iter()
            .filter(|path| fingerprints.get(*path) != next_fingerprints.get(*path))
            .cloned()
            .collect::<Vec<_>>();
        fingerprints = next_fingerprints;
        let reload_started = Instant::now();
        let analysis_started = Instant::now();
        write_development_status(
            target,
            "compiling",
            generation + 1,
            mode,
            "source change detected; recompiling",
        );
        eprintln!("reload: source change detected; recompiling");
        let analysis_result = analysis_cache.analyze_with_overlays(target, &HashMap::new());
        let analysis_outcome = analysis_cache.last_outcome();
        if let Some(outcome) = analysis_outcome {
            eprintln!("reload: {}", development_analysis_summary(outcome));
        }
        let analysis = match analysis_result {
            Ok(analysis) => analysis,
            Err(diagnostics) => {
                let (_, sources) = fluxc::project::check_with_sources(target);
                report_diagnostics(target, &diagnostics, &sources);
                watch_paths = merge_watch_paths(target, &watch_paths, &sources);
                fingerprints = watch_fingerprints(&watch_paths);
                write_development_status(
                    target,
                    "compile_error",
                    generation,
                    mode,
                    "compile failed; keeping the last good process",
                );
                status_state = "compile_error";
                eprintln!("reload: compile failed; keeping the last good process");
                continue;
            }
        };
        let next_development_abi = analysis.development_abi();
        let abi_compatible = next_development_abi == development_abi;
        let state_boundary = analysis.development_state_boundary_from(&running_analysis);
        let analysis_ms = analysis_started.elapsed().as_millis();
        let sources = analysis.sources.clone();
        let source_paths = sources
            .iter()
            .map(|source| source.path.clone())
            .collect::<HashSet<_>>();
        let source_only_change = !changed_paths.is_empty()
            && changed_paths.iter().all(|path| source_paths.contains(path));
        if source_only_change
            && abi_compatible
            && let Some(process) = child.as_ref()
            && let Some(patch) = analysis.development_ui_string_patch_from(&running_analysis)
        {
            let apply_started = Instant::now();
            let patch_is_empty = patch.is_empty();
            let dispatched = if patch_is_empty {
                let _ = fs::remove_file(&hot_reload_patch_path);
                true
            } else {
                write_development_ui_string_patch(&hot_reload_patch_path, &patch).is_ok()
                    && signal_development_ui_patch(process)
            };
            if dispatched {
                generation += 1;
                let timing = DevelopmentReloadTiming {
                    analysis_ms,
                    codegen_ms: 0,
                    native_ms: 0,
                    restart_ms: 0,
                    apply_ms: apply_started.elapsed().as_millis(),
                    total_ms: reload_started.elapsed().as_millis(),
                    abi_compatible: true,
                    abi: next_development_abi,
                    reload_method: if patch_is_empty {
                        "in_process_unchanged"
                    } else {
                        "in_process_string"
                    },
                    state_root_compatible: state_boundary.root_compatible,
                    state_preserved: state_boundary.preserved.len(),
                    state_reset: state_boundary.reset.len(),
                    state_dropped: state_boundary.dropped.len(),
                    nested_state_compatible: state_boundary.nested_compatible.len(),
                    nested_state_changed: state_boundary.nested_changed.len(),
                    nested_state_removed: state_boundary.nested_removed.len(),
                };
                development_abi = next_development_abi;
                running_analysis = analysis;
                watch_paths = project_watch_paths(target, &sources);
                fingerprints = watch_fingerprints(&watch_paths);
                last_analysis_outcome = analysis_outcome;
                last_codegen_outcome = None;
                last_reload_timing = Some(timing);
                write_development_status_with_build(
                    target,
                    "hot_applied",
                    generation,
                    mode,
                    if patch_is_empty {
                        "compatible static UI source change required no runtime patch"
                    } else {
                        "applied compatible static UI change in process"
                    },
                    last_analysis_outcome,
                    last_codegen_outcome,
                    last_reload_timing,
                );
                status_state = "hot_applied";
                if patch_is_empty {
                    eprintln!(
                        "reload: compatible static UI source change required no runtime patch; kept process running"
                    );
                } else {
                    eprintln!(
                        "reload: hot-applied {} static UI change{} without restarting",
                        patch.len(),
                        if patch.len() == 1 { "" } else { "s" }
                    );
                }
                eprintln!(
                    "reload: ready in {}ms (analysis {}ms, apply {}ms)",
                    timing.total_ms, timing.analysis_ms, timing.apply_ms
                );
                continue;
            }
            let _ = fs::remove_file(&hot_reload_patch_path);
            eprintln!("reload: in-process UI patch unavailable; falling back to rebuild");
        }
        let codegen_started = Instant::now();
        let generated = match analysis_cache.emit_c_for_target_cached(
            target,
            &analysis,
            fluxc::codegen::NativeTarget::Linux,
        ) {
            Ok(generated) => generated,
            Err(diagnostic) => {
                report_diagnostics(target, &[diagnostic], &sources);
                watch_paths = merge_watch_paths(target, &watch_paths, &sources);
                fingerprints = watch_fingerprints(&watch_paths);
                write_development_status(
                    target,
                    "compile_error",
                    generation,
                    mode,
                    "compile failed; keeping the last good process",
                );
                status_state = "compile_error";
                eprintln!("reload: compile failed; keeping the last good process");
                continue;
            }
        };
        let codegen_ms = codegen_started.elapsed().as_millis();
        let codegen_outcome = analysis_cache.last_codegen_outcome();
        if let Some(outcome) = codegen_outcome {
            eprintln!("reload: {}", development_codegen_summary(outcome));
        }
        if source_only_change && abi_compatible && child.is_some() && generated == running_generated
        {
            generation += 1;
            let timing = DevelopmentReloadTiming {
                analysis_ms,
                codegen_ms,
                native_ms: 0,
                restart_ms: 0,
                apply_ms: 0,
                total_ms: reload_started.elapsed().as_millis(),
                abi_compatible: true,
                abi: next_development_abi,
                reload_method: "in_process_unchanged",
                state_root_compatible: state_boundary.root_compatible,
                state_preserved: state_boundary.preserved.len(),
                state_reset: state_boundary.reset.len(),
                state_dropped: state_boundary.dropped.len(),
                nested_state_compatible: state_boundary.nested_compatible.len(),
                nested_state_changed: state_boundary.nested_changed.len(),
                nested_state_removed: state_boundary.nested_removed.len(),
            };
            development_abi = next_development_abi;
            running_analysis = analysis;
            running_generated = generated;
            watch_paths = project_watch_paths(target, &sources);
            fingerprints = watch_fingerprints(&watch_paths);
            last_analysis_outcome = analysis_outcome;
            last_codegen_outcome = codegen_outcome;
            last_reload_timing = Some(timing);
            write_development_status_with_build(
                target,
                "hot_applied",
                generation,
                mode,
                "compatible source change produced identical native code",
                last_analysis_outcome,
                last_codegen_outcome,
                last_reload_timing,
            );
            status_state = "hot_applied";
            eprintln!("reload: generated native code unchanged; kept process running");
            eprintln!(
                "reload: ready in {}ms (analysis {}ms, codegen {}ms)",
                timing.total_ms, timing.analysis_ms, timing.codegen_ms
            );
            continue;
        }

        generation += 1;
        let next_binary = development_binary_path(generation);
        let native_package = native_package_config_for_target(target)?;
        let native_started = Instant::now();
        if let Err(message) =
            build_development_native(&generated, &next_binary, mode, native_package.as_ref())
        {
            write_development_status(target, "compile_error", generation, mode, &message);
            status_state = "compile_error";
            eprintln!("reload: {message}");
            let _ = fs::remove_file(&next_binary);
            continue;
        }
        let native_ms = native_started.elapsed().as_millis();

        let restart_started = Instant::now();
        stop_child_for_reload(&mut child);
        let previous_binary = std::mem::replace(&mut binary, next_binary);
        child = Some(spawn_development_binary(&binary, target)?);
        let restart_ms = restart_started.elapsed().as_millis();
        let timing = DevelopmentReloadTiming {
            analysis_ms,
            codegen_ms,
            native_ms,
            restart_ms,
            apply_ms: 0,
            total_ms: reload_started.elapsed().as_millis(),
            abi_compatible,
            abi: next_development_abi,
            reload_method: "restart",
            state_root_compatible: state_boundary.root_compatible,
            state_preserved: state_boundary.preserved.len(),
            state_reset: state_boundary.reset.len(),
            state_dropped: state_boundary.dropped.len(),
            nested_state_compatible: state_boundary.nested_compatible.len(),
            nested_state_changed: state_boundary.nested_changed.len(),
            nested_state_removed: state_boundary.nested_removed.len(),
        };
        development_abi = next_development_abi;
        running_analysis = analysis;
        running_generated = generated;
        let _ = fs::remove_file(previous_binary);
        watch_paths = project_watch_paths(target, &sources);
        fingerprints = watch_fingerprints(&watch_paths);
        last_analysis_outcome = analysis_outcome;
        last_codegen_outcome = codegen_outcome;
        last_reload_timing = Some(timing);
        write_development_status_with_build(
            target,
            "restarted",
            generation,
            mode,
            "rebuilt and restarted after source change",
            last_analysis_outcome,
            last_codegen_outcome,
            last_reload_timing,
        );
        status_state = "restarted";
        eprintln!(
            "reload: development ABI {}",
            if timing.abi_compatible {
                "compatible"
            } else {
                "changed; controlled restart required"
            }
        );
        eprintln!(
            "reload: state boundary {} • preserved {} • reset {} • dropped {}",
            if state_boundary.root_compatible {
                "root compatible"
            } else {
                "root changed"
            },
            state_boundary.preserved.len(),
            state_boundary.reset.len(),
            state_boundary.dropped.len()
        );
        eprintln!(
            "reload: nested state boundary compatible {} • changed {} • removed {}",
            state_boundary.nested_compatible.len(),
            state_boundary.nested_changed.len(),
            state_boundary.nested_removed.len()
        );
        if !state_boundary.reset.is_empty() {
            eprintln!("reload: reset state: {}", state_boundary.reset.join(", "));
        }
        if !state_boundary.dropped.is_empty() {
            eprintln!(
                "reload: dropped state: {}",
                state_boundary.dropped.join(", ")
            );
        }
        eprintln!("reload: rebuilt and restarted after source change");
        eprintln!(
            "reload: ready in {}ms (analysis {}ms, codegen {}ms, native {}ms, restart {}ms)",
            timing.total_ms,
            timing.analysis_ms,
            timing.codegen_ms,
            timing.native_ms,
            timing.restart_ms
        );
    }
}

fn write_development_status(
    target: &Path,
    state: &str,
    generation: usize,
    mode: BuildMode,
    message: &str,
) {
    write_development_status_with_build(target, state, generation, mode, message, None, None, None);
}

#[derive(Clone, Copy)]
struct DevelopmentReloadTiming {
    analysis_ms: u128,
    codegen_ms: u128,
    native_ms: u128,
    restart_ms: u128,
    apply_ms: u128,
    total_ms: u128,
    abi_compatible: bool,
    abi: fluxc::project::DevelopmentAbi,
    reload_method: &'static str,
    state_root_compatible: bool,
    state_preserved: usize,
    state_reset: usize,
    state_dropped: usize,
    nested_state_compatible: usize,
    nested_state_changed: usize,
    nested_state_removed: usize,
}

fn development_analysis_summary(outcome: fluxc::project::ProjectAnalysisOutcome) -> String {
    match outcome {
        fluxc::project::ProjectAnalysisOutcome::Cached => {
            "analysis reused cached graph".to_string()
        }
        fluxc::project::ProjectAnalysisOutcome::Incremental { rechecked_modules } => format!(
            "incremental analysis rechecked {rechecked_modules} module{}",
            if rechecked_modules == 1 { "" } else { "s" }
        ),
        fluxc::project::ProjectAnalysisOutcome::Full => {
            "analysis performed full typecheck".to_string()
        }
    }
}

fn development_codegen_summary(outcome: fluxc::project::ProjectCodegenOutcome) -> String {
    match outcome {
        fluxc::project::ProjectCodegenOutcome::Cached => "codegen reused cached C".to_string(),
        fluxc::project::ProjectCodegenOutcome::Incremental {
            reused_functions,
            regenerated_functions,
            reused_helpers,
            regenerated_helpers,
            reused_runtime_fragments,
            regenerated_runtime_fragments,
            reused_application_fragments,
            regenerated_application_fragments,
        } => format!(
            "incremental codegen reused {reused_functions} function{}, {reused_helpers} generated helper{}, {reused_runtime_fragments} runtime fragment{}, and {reused_application_fragments} application fragment{}; regenerated {regenerated_functions} function{}, {regenerated_helpers} generated helper{}, {regenerated_runtime_fragments} runtime fragment{}, and {regenerated_application_fragments} application fragment{}",
            if reused_functions == 1 { "" } else { "s" },
            if reused_helpers == 1 { "" } else { "s" },
            if reused_runtime_fragments == 1 {
                ""
            } else {
                "s"
            },
            if reused_application_fragments == 1 {
                ""
            } else {
                "s"
            },
            if regenerated_functions == 1 { "" } else { "s" },
            if regenerated_helpers == 1 { "" } else { "s" },
            if regenerated_runtime_fragments == 1 {
                ""
            } else {
                "s"
            },
            if regenerated_application_fragments == 1 {
                ""
            } else {
                "s"
            }
        ),
        fluxc::project::ProjectCodegenOutcome::Full => "codegen emitted full C".to_string(),
    }
}

fn write_development_status_with_build(
    target: &Path,
    state: &str,
    generation: usize,
    mode: BuildMode,
    message: &str,
    analysis_outcome: Option<fluxc::project::ProjectAnalysisOutcome>,
    codegen_outcome: Option<fluxc::project::ProjectCodegenOutcome>,
    timing: Option<DevelopmentReloadTiming>,
) {
    let Ok(path) = fluxc::project::development_status_path(target) else {
        return;
    };
    let updated_unix_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or(0);
    let analysis_fields = match analysis_outcome {
        Some(fluxc::project::ProjectAnalysisOutcome::Cached) => {
            ",\"analysis\":\"cached\",\"rechecked_modules\":0".to_string()
        }
        Some(fluxc::project::ProjectAnalysisOutcome::Incremental { rechecked_modules }) => {
            format!(",\"analysis\":\"incremental\",\"rechecked_modules\":{rechecked_modules}")
        }
        Some(fluxc::project::ProjectAnalysisOutcome::Full) => {
            ",\"analysis\":\"full\",\"rechecked_modules\":0".to_string()
        }
        None => String::new(),
    };
    let codegen_fields = match codegen_outcome {
        Some(fluxc::project::ProjectCodegenOutcome::Cached) => {
            ",\"codegen\":\"cached\"".to_string()
        }
        Some(fluxc::project::ProjectCodegenOutcome::Incremental {
            reused_functions,
            regenerated_functions,
            reused_helpers,
            regenerated_helpers,
            reused_runtime_fragments,
            regenerated_runtime_fragments,
            reused_application_fragments,
            regenerated_application_fragments,
        }) => format!(
            ",\"codegen\":\"incremental\",\"reused_functions\":{reused_functions},\"regenerated_functions\":{regenerated_functions},\"reused_helpers\":{reused_helpers},\"regenerated_helpers\":{regenerated_helpers},\"reused_runtime_fragments\":{reused_runtime_fragments},\"regenerated_runtime_fragments\":{regenerated_runtime_fragments},\"reused_application_fragments\":{reused_application_fragments},\"regenerated_application_fragments\":{regenerated_application_fragments}"
        ),
        Some(fluxc::project::ProjectCodegenOutcome::Full) => ",\"codegen\":\"full\"".to_string(),
        None => String::new(),
    };
    let timing_fields = timing
        .map(|timing| {
            format!(
                ",\"analysis_ms\":{},\"codegen_ms\":{},\"native_ms\":{},\"restart_ms\":{},\"apply_ms\":{},\"reload_total_ms\":{},\"reload_method\":{},\"abi_compatible\":{},\"abi_version\":{},\"abi_fingerprint\":\"{:016x}\",\"state_root_compatible\":{},\"state_preserved\":{},\"state_reset\":{},\"state_dropped\":{},\"state_nested_compatible\":{},\"state_nested_changed\":{},\"state_nested_removed\":{}",
                timing.analysis_ms,
                timing.codegen_ms,
                timing.native_ms,
                timing.restart_ms,
                timing.apply_ms,
                timing.total_ms,
                json_string(timing.reload_method),
                timing.abi_compatible,
                timing.abi.version,
                timing.abi.fingerprint,
                timing.state_root_compatible,
                timing.state_preserved,
                timing.state_reset,
                timing.state_dropped,
                timing.nested_state_compatible,
                timing.nested_state_changed,
                timing.nested_state_removed
            )
        })
        .unwrap_or_default();
    let payload = format!(
        "{{\"version\":1,\"state\":{},\"generation\":{generation},\"mode\":{},\"runner_pid\":{},\"updated_unix_ms\":{updated_unix_ms},\"message\":{}{}{}{} }}\n",
        json_string(state),
        json_string(mode.name()),
        std::process::id(),
        json_string(message),
        analysis_fields,
        codegen_fields,
        timing_fields,
    );
    let temp = path.with_file_name(format!(
        ".{}.{}.tmp",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("fluxc-run-status"),
        std::process::id()
    ));
    if fs::write(&temp, payload).is_err() {
        let _ = fs::remove_file(&temp);
        return;
    }
    if fs::rename(&temp, &path).is_err() {
        let _ = fs::remove_file(&path);
        let _ = fs::rename(&temp, &path);
    }
    let _ = fs::remove_file(&temp);
}

fn json_string(input: &str) -> String {
    let mut output = String::with_capacity(input.len() + 2);
    output.push('"');
    for ch in input.chars() {
        match ch {
            '"' => output.push_str("\\\""),
            '\\' => output.push_str("\\\\"),
            '\n' => output.push_str("\\n"),
            '\r' => output.push_str("\\r"),
            '\t' => output.push_str("\\t"),
            ch if ch < ' ' => output.push_str(&format!("\\u{:04x}", ch as u32)),
            ch => output.push(ch),
        }
    }
    output.push('"');
    output
}

fn start_development_build(
    target: &Path,
    generation: usize,
    mode: BuildMode,
    analysis_cache: &mut fluxc::project::ProjectAnalysisCache,
) -> Result<
    (
        Option<Child>,
        PathBuf,
        Vec<PathBuf>,
        fluxc::project::DevelopmentAbi,
        fluxc::project::ProjectAnalysis,
        String,
    ),
    CliError,
> {
    let analysis = match analysis_cache.analyze_with_overlays(target, &HashMap::new()) {
        Ok(analysis) => analysis,
        Err(diagnostics) => {
            let (_, sources) = fluxc::project::check_with_sources(target);
            report_diagnostics(target, &diagnostics, &sources);
            return Err(CliError::Reported);
        }
    };
    let sources = analysis.sources.clone();
    let generated = match analysis_cache.emit_c_for_target_cached(
        target,
        &analysis,
        fluxc::codegen::NativeTarget::Linux,
    ) {
        Ok(generated) => generated,
        Err(diagnostic) => {
            report_diagnostics(target, &[diagnostic], &sources);
            return Err(CliError::Reported);
        }
    };
    let binary = development_binary_path(generation);
    let native_package = native_package_config_for_target(target)?;
    build_development_native(&generated, &binary, mode, native_package.as_ref())?;
    let child = spawn_development_binary(&binary, target)?;
    let watch_paths = project_watch_paths(target, &sources);
    let development_abi = analysis.development_abi();
    Ok((
        Some(child),
        binary,
        watch_paths,
        development_abi,
        analysis,
        generated,
    ))
}

fn spawn_development_binary(path: &Path, target: &Path) -> Result<Child, CliError> {
    let manifest_path = if target.is_dir() {
        Some(target.join("flux.toml"))
    } else if target.file_name().and_then(|name| name.to_str()) == Some("flux.toml") {
        Some(target.to_path_buf())
    } else {
        None
    };
    let mut command = Command::new(path);
    command.env(
        "FLUX_RELOAD_STATE_PATH",
        development_reload_state_path(target),
    );
    command.env(
        "FLUX_HOT_RELOAD_PATCH_PATH",
        development_hot_reload_patch_path(target),
    );
    if let Some(manifest_path) = manifest_path
        && let Ok(manifest) = fluxc::project::read_manifest(&manifest_path)
        && let Some(asset_root) = manifest.assets
    {
        command.env("FLUX_ASSET_ROOT", asset_root);
    }
    command
        .stdin(if io::stdin().is_terminal() {
            Stdio::null()
        } else {
            Stdio::inherit()
        })
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|error| {
            CliError::Message(format!(
                "failed to launch development binary '{}': {error}",
                path.display()
            ))
        })
}

fn stop_child(child: &mut Option<Child>) {
    let Some(mut process) = child.take() else {
        return;
    };
    if process.try_wait().ok().flatten().is_none() {
        let _ = process.kill();
    }
    let _ = process.wait();
}

fn stop_child_for_reload(child: &mut Option<Child>) {
    let Some(mut process) = child.take() else {
        return;
    };
    if process.try_wait().ok().flatten().is_none() {
        #[cfg(unix)]
        {
            let _ = Command::new("kill")
                .args(["-TERM", &process.id().to_string()])
                .status();
            let deadline = Instant::now() + Duration::from_millis(750);
            while process.try_wait().ok().flatten().is_none() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
            }
        }
        if process.try_wait().ok().flatten().is_none() {
            let _ = process.kill();
        }
    }
    let _ = process.wait();
}

fn development_reload_state_path(target: &Path) -> PathBuf {
    let mut path = std::env::temp_dir();
    let target_hash = target.to_string_lossy().bytes().fold(0_u64, |hash, byte| {
        hash.wrapping_mul(16777619).wrapping_add(u64::from(byte))
    });
    path.push(format!(
        "fluxc-run-{}-{target_hash:016x}.state",
        std::process::id()
    ));
    path
}

fn development_hot_reload_patch_path(target: &Path) -> PathBuf {
    let mut path = std::env::temp_dir();
    let target_hash = target.to_string_lossy().bytes().fold(0_u64, |hash, byte| {
        hash.wrapping_mul(16777619).wrapping_add(u64::from(byte))
    });
    path.push(format!(
        "fluxc-run-{}-{target_hash:016x}.patch",
        std::process::id()
    ));
    path
}

fn write_development_ui_string_patch(
    path: &Path,
    patch: &[fluxc::project::DevelopmentUiStringPatch],
) -> io::Result<()> {
    let count = u32::try_from(patch.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "too many UI patch records"))?;
    let temporary = path.with_extension(format!("patch-tmp-{}", std::process::id()));
    let result = (|| {
        let mut file = fs::File::create(&temporary)?;
        file.write_all(b"FLXP")?;
        file.write_all(&2_u32.to_ne_bytes())?;
        file.write_all(&count.to_ne_bytes())?;
        for record in patch {
            let name = record.element.as_bytes();
            let property = record.property.as_bytes();
            let value = record.value.as_bytes();
            let name_length = u32::try_from(name.len()).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "UI patch element name is too long",
                )
            })?;
            let property_length = u32::try_from(property.len()).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidData, "UI patch property is too long")
            })?;
            let value_length = u32::try_from(value.len()).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidData, "UI patch value is too long")
            })?;
            if name_length > 1024 || property_length > 128 || value_length > 65536 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "UI patch record exceeds the native reload bounds",
                ));
            }
            file.write_all(&name_length.to_ne_bytes())?;
            file.write_all(&property_length.to_ne_bytes())?;
            file.write_all(&value_length.to_ne_bytes())?;
            file.write_all(name)?;
            file.write_all(property)?;
            file.write_all(value)?;
        }
        file.sync_all()?;
        fs::rename(&temporary, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

fn signal_development_ui_patch(process: &Child) -> bool {
    #[cfg(unix)]
    {
        return Command::new("kill")
            .args(["-USR1", &process.id().to_string()])
            .status()
            .is_ok_and(|status| status.success());
    }
    #[cfg(not(unix))]
    {
        let _ = process;
        false
    }
}

fn development_binary_path(generation: usize) -> PathBuf {
    let suffix = if cfg!(windows) { ".exe" } else { "" };
    env::temp_dir().join(format!(
        "fluxc-run-{}-{generation}{suffix}",
        std::process::id()
    ))
}

fn project_watch_paths(target: &Path, sources: &[fluxc::project::ProjectSource]) -> Vec<PathBuf> {
    let mut paths = sources
        .iter()
        .map(|source| source.path.clone())
        .collect::<HashSet<_>>();
    let manifest = if target.is_dir() {
        Some(target.join("flux.toml"))
    } else if target.file_name().and_then(|name| name.to_str()) == Some("flux.toml") {
        Some(target.to_path_buf())
    } else {
        None
    };
    if let Some(manifest) = manifest {
        paths.insert(fs::canonicalize(&manifest).unwrap_or(manifest));
    }
    let mut paths = paths.into_iter().collect::<Vec<_>>();
    paths.sort();
    paths
}

fn merge_watch_paths(
    target: &Path,
    previous: &[PathBuf],
    sources: &[fluxc::project::ProjectSource],
) -> Vec<PathBuf> {
    let mut paths = previous.iter().cloned().collect::<HashSet<_>>();
    paths.extend(project_watch_paths(target, sources));
    let mut paths = paths.into_iter().collect::<Vec<_>>();
    paths.sort();
    paths
}

fn watch_fingerprints(paths: &[PathBuf]) -> HashMap<PathBuf, Option<u64>> {
    paths
        .iter()
        .map(|path| (path.clone(), file_fingerprint(path)))
        .collect()
}

fn debounce_changes(
    paths: &[PathBuf],
    mut latest: HashMap<PathBuf, Option<u64>>,
) -> HashMap<PathBuf, Option<u64>> {
    let mut stable_since = Instant::now();
    loop {
        thread::sleep(Duration::from_millis(40));
        let current = watch_fingerprints(paths);
        if current != latest {
            latest = current;
            stable_since = Instant::now();
            continue;
        }
        if stable_since.elapsed() >= Duration::from_millis(120) {
            return latest;
        }
    }
}

fn file_fingerprint(path: &Path) -> Option<u64> {
    let bytes = fs::read(path).ok()?;
    let mut hash = 0xcbf29ce484222325u64;
    for byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    Some(hash)
}

fn validate_project(path: &Path) -> Result<Vec<fluxc::project::ProjectSource>, CliError> {
    let (diagnostics, sources) = fluxc::project::check_with_sources(path);
    if diagnostics.is_empty() {
        return Ok(sources);
    }
    report_diagnostics(path, &diagnostics, &sources);
    Err(CliError::Reported)
}

fn check_workspace_with_sources(
    target: &Path,
) -> (Vec<Diagnostic>, Vec<fluxc::project::ProjectSource>) {
    let targets = match fluxc::project::workspace_package_targets(target) {
        Ok(targets) => targets,
        Err(diagnostics) => return (diagnostics, Vec::new()),
    };
    let mut diagnostics = Vec::new();
    let mut sources = Vec::new();
    for package in targets {
        let (package_diagnostics, package_sources) = fluxc::project::check_with_sources(&package);
        diagnostics.extend(package_diagnostics);
        sources.extend(package_sources);
    }
    (diagnostics, sources)
}

fn report_diagnostics(
    target: &Path,
    diagnostics: &[Diagnostic],
    project_sources: &[fluxc::project::ProjectSource],
) {
    let mut sources = project_sources
        .iter()
        .map(|source| {
            DiagnosticSource::new(
                source.source_id,
                source.path.display().to_string(),
                source.text.clone(),
            )
        })
        .collect::<Vec<_>>();
    add_target_source_context(target, &mut sources);
    report_diagnostic_context(diagnostics, &sources);
}

fn report_diagnostic_context(diagnostics: &[Diagnostic], sources: &[DiagnosticSource]) {
    let rendered = fluxc::render_diagnostics(
        diagnostics,
        sources,
        TerminalRenderOptions {
            width: terminal_width(),
            color: terminal_color_enabled(),
        },
    );
    eprint!("{rendered}");
}

fn add_target_source_context(target: &Path, sources: &mut Vec<DiagnosticSource>) {
    let candidate = if target.is_dir() {
        target.join("flux.toml")
    } else {
        target.to_path_buf()
    };
    let Ok(canonical) = fs::canonicalize(&candidate) else {
        return;
    };
    let source_id = fluxc::SourceId::from_name(canonical.to_string_lossy().as_ref());
    if sources.iter().any(|source| source.source_id == source_id) {
        return;
    }
    let Ok(text) = fs::read_to_string(&canonical) else {
        return;
    };
    sources.push(DiagnosticSource::new(
        source_id,
        canonical.display().to_string(),
        text,
    ));
}

fn canonical_source_id(path: &Path) -> fluxc::SourceId {
    fs::canonicalize(path)
        .ok()
        .map(|path| fluxc::SourceId::from_name(path.to_string_lossy().as_ref()))
        .unwrap_or(fluxc::SourceId::UNKNOWN)
}

fn terminal_width() -> usize {
    if let Ok(columns) = env::var("COLUMNS")
        && let Ok(width) = columns.parse::<usize>()
        && width >= 24
    {
        return width.clamp(24, 240);
    }
    if io::stderr().is_terminal()
        && let Ok(output) = Command::new("tput").arg("cols").output()
        && output.status.success()
        && let Ok(text) = std::str::from_utf8(&output.stdout)
        && let Ok(width) = text.trim().parse::<usize>()
    {
        return width.clamp(24, 240);
    }
    100
}

fn terminal_color_enabled() -> bool {
    if env::var_os("NO_COLOR").is_some() {
        return false;
    }
    if env::var("FORCE_COLOR").is_ok_and(|value| value != "0" && !value.is_empty())
        || env::var("CLICOLOR_FORCE").is_ok_and(|value| value != "0" && !value.is_empty())
    {
        return true;
    }
    if env::var("TERM").is_ok_and(|term| term == "dumb") {
        return false;
    }
    io::stderr().is_terminal()
}

fn analysis_options(command: &str, args: &[String]) -> Result<AnalysisOptions, String> {
    let mut json = false;
    let mut locked = false;
    for flag in args {
        match flag.as_str() {
            "--json" if !json => json = true,
            "--locked" if !locked => locked = true,
            "--json" => return Err("'--json' may only be specified once".to_string()),
            "--locked" => return Err("'--locked' may only be specified once".to_string()),
            _ => {
                return Err(format!(
                    "{command} syntax is '{command} <file.flux|package-dir|flux.toml> [--json] [--locked]'"
                ));
            }
        }
    }
    Ok(AnalysisOptions { json, locked })
}

fn waydroid_running() -> Result<bool, String> {
    let output = output_with_timeout(
        Command::new("waydroid").arg("status"),
        Duration::from_secs(3),
    )
    .map_err(|error| format!("Waydroid unavailable ({error})"))?
    .ok_or_else(|| "Waydroid status timed out after 3 seconds".to_string())?;
    if !output.status.success() {
        return Ok(false);
    }
    Ok(waydroid_status_is_running(&String::from_utf8_lossy(
        &output.stdout,
    )))
}

fn waydroid_status_is_running(output: &str) -> bool {
    let session_running = output.lines().any(|line| {
        line.split_once(':')
            .is_some_and(|(name, value)| name.trim() == "Session" && value.trim() == "RUNNING")
    });
    let container_running = output.lines().any(|line| {
        line.split_once(':')
            .is_some_and(|(name, value)| name.trim() == "Container" && value.trim() == "RUNNING")
    });
    session_running && container_running
}

fn run_devices() -> Result<(), CliError> {
    println!("Flux devices");
    if cfg!(target_os = "linux") {
        let (display, status) = if let Some(display) = env::var_os("WAYLAND_DISPLAY") {
            (format!("Wayland ({})", display.to_string_lossy()), "ready")
        } else if let Some(display) = env::var_os("DISPLAY") {
            (format!("X11 ({})", display.to_string_lossy()), "ready")
        } else {
            ("no active graphical display".to_string(), "unavailable")
        };
        println!("  linux-desktop  {status:11} GTK4 · {display}");
    }

    let waydroid = waydroid_running().unwrap_or(false);
    match adb_devices() {
        Ok(devices) if devices.is_empty() && waydroid => {
            println!("  android        ready       waydroid · local container");
        }
        Ok(devices) if devices.is_empty() => {
            println!("  android        unavailable no connected adb device");
        }
        Ok(devices) => {
            for device in devices {
                println!(
                    "  android        {:11} {}{}",
                    device.status,
                    device.serial,
                    if device.description.is_empty() {
                        String::new()
                    } else {
                        format!(" · {}", device.description)
                    }
                );
            }
            if waydroid {
                println!("  android        ready       waydroid · local container");
            }
        }
        Err(message) if waydroid => {
            println!("  android        ready       waydroid · local container ({message})");
        }
        Err(message) => println!("  android        unavailable {message}"),
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
struct AdbDevice {
    serial: String,
    status: String,
    description: String,
}

fn adb_devices() -> Result<Vec<AdbDevice>, String> {
    let output = output_with_timeout(
        Command::new(adb_path()).args(["devices", "-l"]),
        Duration::from_secs(3),
    )
    .map_err(|error| format!("adb unavailable ({error})"))?
    .ok_or_else(|| "adb device discovery timed out after 3 seconds".to_string())?;
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr)
            .lines()
            .next()
            .unwrap_or("adb devices failed")
            .trim()
            .to_string();
        return Err(detail);
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(parse_adb_devices(&stdout))
}

fn parse_adb_devices(output: &str) -> Vec<AdbDevice> {
    output
        .lines()
        .skip_while(|line| !line.starts_with("List of devices"))
        .skip(1)
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let serial = fields.next()?;
            let status = fields.next()?;
            let description = fields.collect::<Vec<_>>().join(" ");
            Some(AdbDevice {
                serial: serial.to_string(),
                status: status.to_string(),
                description,
            })
        })
        .collect()
}

fn adb_path() -> PathBuf {
    env::var_os("FLUX_ADB")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("adb"))
}

fn android_abi_from_runtime(value: &str) -> Option<AndroidAbi> {
    match value.trim() {
        "arm64-v8a" => Some(AndroidAbi::Arm64V8a),
        "x86_64" => Some(AndroidAbi::X86_64),
        "armeabi-v7a" | "armeabi" => Some(AndroidAbi::ArmeabiV7a),
        _ => None,
    }
}

fn adb_device_abi(serial: &str) -> Option<AndroidAbi> {
    let output = output_with_timeout(
        Command::new(adb_path()).args(["-s", serial, "shell", "getprop", "ro.product.cpu.abi"]),
        Duration::from_secs(3),
    )
    .ok()??;
    output
        .status
        .success()
        .then(|| android_abi_from_runtime(&String::from_utf8_lossy(&output.stdout)))
        .flatten()
}

fn waydroid_runtime_abi() -> Option<AndroidAbi> {
    let output = output_with_timeout(
        Command::new("waydroid").args(["prop", "get", "ro.product.cpu.abi"]),
        Duration::from_secs(3),
    )
    .ok()??;
    output
        .status
        .success()
        .then(|| android_abi_from_runtime(&String::from_utf8_lossy(&output.stdout)))
        .flatten()
}

fn detect_android_run_abi(requested_device: Option<&str>) -> Option<AndroidAbi> {
    if let Some(requested) = requested_device {
        if requested.eq_ignore_ascii_case("waydroid") {
            return waydroid_running()
                .ok()
                .filter(|running| *running)
                .and_then(|_| waydroid_runtime_abi());
        }
        return adb_devices()
            .ok()?
            .into_iter()
            .find(|device| device.status == "device" && device.serial == requested)
            .and_then(|device| adb_device_abi(&device.serial));
    }

    let ready = adb_devices()
        .unwrap_or_default()
        .into_iter()
        .filter(|device| device.status == "device")
        .collect::<Vec<_>>();
    if let [device] = ready.as_slice()
        && let Some(abi) = adb_device_abi(&device.serial)
    {
        return Some(abi);
    }
    if waydroid_running().unwrap_or(false)
        && let Some(abi) = waydroid_runtime_abi()
    {
        return Some(abi);
    }
    None
}

fn manage_native_cache(args: &[String]) -> Result<(), CliError> {
    match args {
        [command] if command == "path" => {
            println!("{}", native_build_cache_dir().display());
            Ok(())
        }
        [command] if command == "prune" => {
            let root = native_build_cache_dir();
            let placeholder = root.join(".prune-active");
            prune_native_cache_directory(
                Some(&root),
                None,
                &placeholder,
                NATIVE_CACHE_RETAINED_ARTIFACTS,
                Duration::ZERO,
            );
            let objects = root.join("objects");
            prune_native_cache_directory(
                Some(&objects),
                Some("o"),
                &placeholder,
                NATIVE_CACHE_RETAINED_ARTIFACTS,
                Duration::ZERO,
            );
            println!("pruned: {}", root.display());
            Ok(())
        }
        [command] if command == "clean" => {
            let root = native_build_cache_dir();
            if root.is_dir() {
                fs::remove_dir_all(&root).map_err(|error| {
                    format!(
                        "failed to remove native cache '{}': {error}",
                        root.display()
                    )
                })?;
                println!("removed: {}", root.display());
            } else {
                println!("cache: nothing to remove at {}", root.display());
            }
            Ok(())
        }
        _ => Err(CliError::Message(
            "cache syntax is 'cache path', 'cache prune', or 'cache clean'".to_string(),
        )),
    }
}

fn clean_target(target: &Path) -> Result<(), CliError> {
    let entry = fluxc::project::resolve_entry(target).map_err(|diagnostics| {
        diagnostics
            .into_iter()
            .map(|diagnostic| diagnostic.to_string())
            .collect::<Vec<_>>()
            .join("\n")
    })?;
    let binary = default_binary_path(&entry);
    let status = fluxc::project::development_status_path(target).ok();
    let mut removed = Vec::new();
    for path in std::iter::once(binary).chain(status) {
        if !path.exists() {
            continue;
        }
        fs::remove_file(&path)
            .map_err(|error| format!("failed to remove '{}': {error}", path.display()))?;
        removed.push(path);
    }
    let cache_root = if target.is_dir() {
        target.to_path_buf()
    } else {
        target
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."))
    };
    for cache in [
        cache_root.join(".flux").join("cache"),
        cache_root.join(".flux").join("ir-cache"),
        cache_root.join(".flux").join("analysis-cache"),
    ] {
        if cache.is_dir() {
            fs::remove_dir_all(&cache)
                .map_err(|error| format!("failed to remove '{}': {error}", cache.display()))?;
            removed.push(cache);
        }
    }
    if removed.is_empty() {
        println!("clean: nothing to remove for {}", target.display());
    } else {
        for path in removed {
            println!("removed: {}", path.display());
        }
    }
    Ok(())
}

fn run_doctor() -> Result<(), CliError> {
    println!("Flux doctor");
    let mut required_ok = true;

    if cfg!(target_os = "linux") {
        println!("  [ok] host: Linux");
    } else {
        println!("  [fail] host: current bootstrap GUI target requires Linux");
        required_ok = false;
    }

    match command_first_line("clang", &["--version"]) {
        Ok(version) => println!("  [ok] clang: {version}"),
        Err(message) => {
            println!("  [fail] clang: {message}");
            required_ok = false;
        }
    }

    match command_first_line("clang", &["-print-prog-name=ld"]) {
        Ok(linker) => match command_first_line(&linker, &["--version"]) {
            Ok(version) => println!("  [ok] linker: {linker} ({version})"),
            Err(message) => {
                println!("  [fail] linker: {linker} ({message})");
                required_ok = false;
            }
        },
        Err(message) => {
            println!("  [fail] linker: {message}");
            required_ok = false;
        }
    }

    match command_first_line("pkg-config", &["--modversion", "gtk4"]) {
        Ok(version) => println!("  [ok] GTK4: {version}"),
        Err(message) => {
            println!("  [fail] GTK4: {message}");
            required_ok = false;
        }
    }

    match find_android_sdk() {
        Ok(sdk) => {
            println!("  [ok] Android SDK: {}", sdk.display());
            match find_android_ndk(&sdk) {
                Ok(ndk) => println!("  [ok] Android NDK: {}", ndk.display()),
                Err(CliError::Message(message)) => println!("  [warn] Android NDK: {message}"),
                Err(CliError::Reported) => unreachable!(),
            }
            match find_android_build_tools(&sdk) {
                Ok(tools) => println!(
                    "  [ok] Android build-tools (aapt2/zipalign/apksigner/d8): {}",
                    tools.display()
                ),
                Err(CliError::Message(message)) => {
                    println!("  [warn] Android build-tools: {message}")
                }
                Err(CliError::Reported) => unreachable!(),
            }
            match command_first_line("javac", &["-version"]) {
                Ok(version) => println!("  [ok] javac (generated Android runtime glue): {version}"),
                Err(message) => println!("  [warn] javac: {message}"),
            }
        }
        Err(CliError::Message(message)) => println!("  [warn] Android SDK: {message}"),
        Err(CliError::Reported) => unreachable!(),
    }
    match command_first_line(adb_path().to_string_lossy().as_ref(), &["version"]) {
        Ok(version) => println!("  [ok] adb: {version}"),
        Err(message) => println!("  [warn] adb: {message}"),
    }
    if waydroid_running().unwrap_or(false) {
        println!("  [ok] Waydroid: session and container running");
    } else {
        println!("  [info] Waydroid: not running (optional Android device transport)");
    }

    match command_first_line("nvim", &["--version"]) {
        Ok(version) => println!("  [ok] Neovim editor dogfood: {version}"),
        Err(message) => println!("  [warn] Neovim editor dogfood unavailable: {message}"),
    }
    match command_first_line("gdb", &["--version"]) {
        Ok(version) => println!("  [ok] GDB debugger: {version}"),
        Err(message) => println!("  [warn] GDB debugger unavailable: {message}"),
    }
    match command_first_line("gprof", &["--version"]) {
        Ok(version) => println!("  [ok] gprof CPU profiler: {version}"),
        Err(message) => println!("  [warn] gprof CPU profiler unavailable: {message}"),
    }
    match command_first_line("memusage", &["--version"]) {
        Ok(version) => println!("  [ok] glibc memusage allocation profiler: {version}"),
        Err(message) => {
            println!("  [warn] glibc memusage allocation profiler unavailable: {message}")
        }
    }
    match command_first_line("perf", &["--version"]) {
        Ok(version) => println!("  [ok] Linux perf sampling profiler: {version}"),
        Err(message) => println!("  [warn] Linux perf sampling profiler unavailable: {message}"),
    }
    match command_first_line("addr2line", &["--version"]) {
        Ok(version) => println!("  [ok] addr2line crash symbolizer: {version}"),
        Err(message) => println!("  [warn] addr2line crash symbolizer unavailable: {message}"),
    }
    match command_first_line("objcopy", &["--version"]) {
        Ok(version) => println!("  [ok] objcopy debug-symbol tool: {version}"),
        Err(message) => println!("  [warn] objcopy debug-symbol tool unavailable: {message}"),
    }
    match command_first_line("tar", &["--version"]) {
        Ok(version) => println!("  [ok] tar package archive tool: {version}"),
        Err(message) => println!("  [warn] tar package archive tool unavailable: {message}"),
    }
    match command_first_line("llvm-cov", &["--version"]) {
        Ok(version) => println!("  [ok] LLVM coverage reporter: {version}"),
        Err(message) => println!("  [warn] LLVM coverage reporter unavailable: {message}"),
    }
    match command_first_line("llvm-profdata", &["--version"]) {
        Ok(version) => println!("  [ok] LLVM coverage profile merger: {version}"),
        Err(message) => println!("  [warn] LLVM coverage profile merger unavailable: {message}"),
    }

    if let Some(display) = env::var_os("WAYLAND_DISPLAY") {
        println!("  [ok] display: Wayland ({})", display.to_string_lossy());
    } else if let Some(display) = env::var_os("DISPLAY") {
        println!("  [ok] display: X11 ({})", display.to_string_lossy());
    } else {
        println!(
            "  [warn] display: no active Wayland/X11 session detected; GUI builds still work but cannot be launched here"
        );
    }

    if required_ok {
        println!("ready: native Flux Linux build prerequisites are available");
        Ok(())
    } else {
        Err(CliError::Message(
            "doctor found missing prerequisites for native Linux Flux apps".to_string(),
        ))
    }
}

fn command_first_line(command: &str, args: &[&str]) -> Result<String, String> {
    let output = Command::new(command)
        .args(args)
        .output()
        .map_err(|error| format!("not available ({error})"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr.lines().next().unwrap_or("command failed").trim();
        return Err(detail.to_string());
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(stdout
        .lines()
        .next()
        .unwrap_or("available")
        .trim()
        .to_string())
}

fn emit_llvm_from_c(c_source: &str) -> Result<String, String> {
    let mut cflags = Vec::new();
    if c_source.contains("#include <gtk/gtk.h>") {
        cflags.extend(pkg_config_flags("--cflags", "gtk4")?);
    }
    if c_source.contains("#include <sqlite3.h>") {
        cflags.extend(pkg_config_flags("--cflags", "sqlite3")?);
    }
    if c_source.contains("#include <libsecret/secret.h>") {
        cflags.extend(pkg_config_flags("--cflags", "libsecret-1")?);
    }
    let mut command = Command::new("clang");
    command
        .args([
            "-S",
            "-emit-llvm",
            "-std=c17",
            "-fwrapv",
            "-x",
            "c",
            "-o",
            "-",
            "-",
        ])
        .args(&cflags)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command
        .spawn()
        .map_err(|error| format!("failed to launch Clang LLVM backend: {error}"))?;
    child
        .stdin
        .take()
        .expect("LLVM backend stdin was configured as piped")
        .write_all(c_source.as_bytes())
        .map_err(|error| format!("failed to send generated C to Clang LLVM backend: {error}"))?;
    let result = child
        .wait_with_output()
        .map_err(|error| format!("failed to wait for Clang LLVM backend: {error}"))?;
    if !result.status.success() {
        return Err(format!(
            "LLVM backend failed:\n{}",
            String::from_utf8_lossy(&result.stderr)
        ));
    }
    String::from_utf8(result.stdout)
        .map_err(|error| format!("Clang LLVM backend produced non-UTF-8 IR: {error}"))
}

fn require_target(args: &[String]) -> Result<&Path, String> {
    if args.len() < 2 {
        return Err(usage());
    }
    Ok(Path::new(&args[1]))
}

fn require_source(args: &[String]) -> Result<&Path, String> {
    require_target(args)
}

fn output_path(args: &[String]) -> Result<Option<PathBuf>, String> {
    if args.is_empty() {
        return Ok(None);
    }
    if args.len() == 2 && args[0] == "-o" {
        return Ok(Some(PathBuf::from(&args[1])));
    }
    Err("output syntax is '-o <path>'".to_string())
}

fn apple_module_name(package_name: &str) -> String {
    let mut module = String::from("Flux_");
    let mut previous_separator = false;
    for ch in package_name.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            module.push(ch);
            previous_separator = false;
        } else if !previous_separator {
            module.push('_');
            previous_separator = true;
        }
    }
    while module.ends_with('_') && module.len() > "Flux_".len() {
        module.pop();
    }
    if module == "Flux_" {
        module.push_str("Package");
    }
    module
}

fn apple_module_map(module: &str) -> String {
    format!("module {module} {{\n    header \"{module}.h\"\n    export *\n}}\n")
}

fn android_build_options(
    args: &[String],
    default_mode: BuildMode,
) -> Result<AndroidBuildOptions, String> {
    let Some(target) = args.first() else {
        return Err(
            "Android build syntax is 'build android <package-dir|flux.toml> [-o artifact] [--mode debug|profile|release] [--abi arm64-v8a|x86_64|armeabi-v7a] [--format apk|aab]'"
                .to_string(),
        );
    };
    let mut output = None;
    let mut mode = default_mode;
    let mut mode_seen = false;
    let mut abi = AndroidAbi::Arm64V8a;
    let mut abi_seen = false;
    let mut device = None;
    let mut kind = AndroidArtifactKind::Apk;
    let mut format_seen = false;
    let mut index = 1usize;
    while index < args.len() {
        match args[index].as_str() {
            "-o" => {
                if output.is_some() {
                    return Err("output path may only be specified once".to_string());
                }
                let Some(path) = args.get(index + 1) else {
                    return Err("'-o' requires an output path".to_string());
                };
                output = Some(PathBuf::from(path));
                index += 2;
            }
            "--mode" => {
                if mode_seen {
                    return Err("build mode may only be specified once".to_string());
                }
                let Some(value) = args.get(index + 1) else {
                    return Err("'--mode' requires debug, profile, or release".to_string());
                };
                mode = BuildMode::parse(value)?;
                mode_seen = true;
                index += 2;
            }
            "--abi" => {
                if abi_seen {
                    return Err("Android ABI may only be specified once".to_string());
                }
                let Some(value) = args.get(index + 1) else {
                    return Err("'--abi' requires an Android ABI".to_string());
                };
                abi = AndroidAbi::parse(value)?;
                abi_seen = true;
                index += 2;
            }
            "--device" => {
                if device.is_some() {
                    return Err("Android device may only be specified once".to_string());
                }
                let Some(value) = args.get(index + 1) else {
                    return Err("'--device' requires an adb serial or 'waydroid'".to_string());
                };
                if value.is_empty() {
                    return Err("'--device' cannot be empty".to_string());
                }
                device = Some(value.clone());
                index += 2;
            }
            "--format" => {
                if format_seen {
                    return Err("Android artifact format may only be specified once".to_string());
                }
                let Some(value) = args.get(index + 1) else {
                    return Err("'--format' requires apk or aab".to_string());
                };
                kind = AndroidArtifactKind::parse(value)?;
                format_seen = true;
                index += 2;
            }
            flag => {
                return Err(format!(
                    "unknown Android option '{flag}'; expected '-o', '--mode', '--abi', '--device', or '--format'"
                ));
            }
        }
    }
    Ok(AndroidBuildOptions {
        target: PathBuf::from(target),
        output,
        mode,
        abi,
        abi_explicit: abi_seen,
        device,
        kind,
    })
}

fn android_publish_options(args: &[String]) -> Result<AndroidPublishOptions, String> {
    let Some(target) = args.first() else {
        return Err(
            "Android publish syntax is 'publish android <package-dir|flux.toml> [-o artifact.aab] [--json]'"
                .to_string(),
        );
    };
    let mut output = None;
    let mut json = false;
    let mut index = 1usize;
    while index < args.len() {
        match args[index].as_str() {
            "-o" => {
                if output.is_some() {
                    return Err("output path may only be specified once".to_string());
                }
                let Some(path) = args.get(index + 1) else {
                    return Err("'-o' requires an output path".to_string());
                };
                if Path::new(path).extension().and_then(|value| value.to_str()) != Some("aab") {
                    return Err("Android publishing output must end in '.aab'".to_string());
                }
                output = Some(PathBuf::from(path));
                index += 2;
            }
            "--json" => {
                if json {
                    return Err("'--json' may only be specified once".to_string());
                }
                json = true;
                index += 1;
            }
            flag => {
                return Err(format!(
                    "unknown Android publish option '{flag}'; expected '-o <artifact.aab>' or '--json'"
                ));
            }
        }
    }
    Ok(AndroidPublishOptions {
        target: PathBuf::from(target),
        output,
        json,
    })
}

fn windows_publish_options(args: &[String]) -> Result<WindowsPublishOptions, String> {
    let Some(target) = args.first() else {
        return Err(
            "Windows publish syntax is 'publish windows <package-dir|flux.toml> --certificate <publisher.pfx> --publisher <identity> [-o artifact.msix] [--target <triple>] [--json]'"
                .to_string(),
        );
    };
    let mut output = None;
    let mut native_target = "x86_64-pc-windows-gnu".to_string();
    let mut certificate = None;
    let mut publisher = None;
    let mut json = false;
    let mut index = 1usize;
    while index < args.len() {
        match args[index].as_str() {
            "-o" => {
                if output.is_some() {
                    return Err("output path may only be specified once".to_string());
                }
                let Some(path) = args.get(index + 1) else {
                    return Err("'-o' requires an output path".to_string());
                };
                if Path::new(path).extension().and_then(|value| value.to_str()) != Some("msix") {
                    return Err("Windows publishing output must end in '.msix'".to_string());
                }
                output = Some(PathBuf::from(path));
                index += 2;
            }
            "--target" => {
                let Some(value) = args.get(index + 1) else {
                    return Err("'--target' requires a Windows Clang target triple".to_string());
                };
                native_target = parse_native_target_triple(value)?;
                if !native_target.contains("windows") {
                    return Err("Windows publishing requires a Windows target triple".to_string());
                }
                index += 2;
            }
            "--certificate" => {
                if certificate.is_some() {
                    return Err("Windows certificate may only be specified once".to_string());
                }
                let Some(path) = args.get(index + 1) else {
                    return Err("'--certificate' requires a certificate path".to_string());
                };
                certificate = Some(PathBuf::from(path));
                index += 2;
            }
            "--publisher" => {
                if publisher.is_some() {
                    return Err("Windows publisher may only be specified once".to_string());
                }
                let Some(value) = args.get(index + 1) else {
                    return Err("'--publisher' requires an Appx publisher identity".to_string());
                };
                publisher = Some(value.clone());
                index += 2;
            }
            "--json" => {
                if json {
                    return Err("'--json' may only be specified once".to_string());
                }
                json = true;
                index += 1;
            }
            flag => {
                return Err(format!(
                    "unknown Windows publish option '{flag}'; expected '-o <artifact.msix>', '--target <triple>', '--certificate <publisher.pfx>', '--publisher <identity>', or '--json'"
                ));
            }
        }
    }
    let certificate = certificate
        .ok_or_else(|| "Windows publishing requires '--certificate <publisher.pfx>'".to_string())?;
    let publisher = publisher
        .ok_or_else(|| "Windows publishing requires '--publisher <identity>'".to_string())?;
    Ok(WindowsPublishOptions {
        target: PathBuf::from(target),
        output,
        native_target,
        certificate,
        publisher,
        json,
    })
}

fn profile_options(args: &[String]) -> Result<ProfileOptions, String> {
    let Some(target) = args.first() else {
        return Err(
            "profile syntax is 'profile <file.flux|package-dir|flux.toml> [--alloc|--leaks|--sample|--timeline|--inspect-ui|--overlay]'"
                .to_string(),
        );
    };
    if target.starts_with('-') {
        return Err("profile requires a Flux source or package target before options".to_string());
    }

    let mut kind = ProfileKind::Cpu;
    let mut mode_seen = false;
    let duplicate = "profile modes '--alloc', '--leaks', '--sample', '--timeline', '--inspect-ui', and '--overlay' are mutually exclusive and may only be supplied once";
    for flag in &args[1..] {
        match flag.as_str() {
            "--alloc" => {
                if mode_seen {
                    return Err(duplicate.to_string());
                }
                kind = ProfileKind::Allocation;
                mode_seen = true;
            }
            "--leaks" => {
                if mode_seen {
                    return Err(duplicate.to_string());
                }
                kind = ProfileKind::Leaks;
                mode_seen = true;
            }
            "--sample" => {
                if mode_seen {
                    return Err(duplicate.to_string());
                }
                kind = ProfileKind::Sampling;
                mode_seen = true;
            }
            "--timeline" => {
                if mode_seen {
                    return Err(duplicate.to_string());
                }
                kind = ProfileKind::Timeline;
                mode_seen = true;
            }
            "--inspect-ui" => {
                if mode_seen {
                    return Err(duplicate.to_string());
                }
                kind = ProfileKind::UiInspector;
                mode_seen = true;
            }
            "--overlay" => {
                if mode_seen {
                    return Err(duplicate.to_string());
                }
                kind = ProfileKind::PerformanceOverlay;
                mode_seen = true;
            }
            _ => {
                return Err(format!(
                    "unknown profile option '{flag}'; expected '--alloc', '--leaks', '--sample', '--timeline', '--inspect-ui', or '--overlay'"
                ));
            }
        }
    }
    Ok(ProfileOptions {
        target: PathBuf::from(target),
        kind,
    })
}

fn test_options(args: &[String]) -> Result<TestOptions, String> {
    let mut mode = BuildMode::Debug;
    let mut mode_seen = false;
    let mut coverage = false;
    let mut deterministic_time = false;
    let mut ui = false;
    let mut ui_seen = false;
    let mut accessibility = false;
    let mut locked = false;
    let mut index = 0usize;
    while index < args.len() {
        match args[index].as_str() {
            "--mode" => {
                if mode_seen {
                    return Err("test mode may only be specified once".to_string());
                }
                let Some(value) = args.get(index + 1) else {
                    return Err("'--mode' requires debug, profile, or release".to_string());
                };
                mode = BuildMode::parse(value)?;
                mode_seen = true;
                index += 2;
            }
            "--coverage" => {
                if coverage {
                    return Err("'--coverage' may only be specified once".to_string());
                }
                coverage = true;
                index += 1;
            }
            "--deterministic-time" => {
                if deterministic_time {
                    return Err("'--deterministic-time' may only be specified once".to_string());
                }
                deterministic_time = true;
                index += 1;
            }
            "--ui" => {
                if ui_seen {
                    return Err("'--ui' may only be specified once".to_string());
                }
                ui = true;
                ui_seen = true;
                index += 1;
            }
            "--accessibility" => {
                if accessibility {
                    return Err("'--accessibility' may only be specified once".to_string());
                }
                accessibility = true;
                ui = true;
                index += 1;
            }
            "--locked" => {
                if locked {
                    return Err("'--locked' may only be specified once".to_string());
                }
                locked = true;
                index += 1;
            }
            flag => {
                return Err(format!(
                    "unknown test option '{flag}'; expected '--mode <debug|profile|release>', '--coverage', '--deterministic-time', '--ui', '--accessibility', or '--locked'"
                ));
            }
        }
    }
    Ok(TestOptions {
        mode,
        coverage,
        deterministic_time,
        ui,
        accessibility,
        locked,
    })
}

fn package_options(args: &[String]) -> Result<PackageOptions, String> {
    let mut output = None;
    let mut mode = BuildMode::Release;
    let mut mode_seen = false;
    let mut format = PackageFormat::Directory;
    let mut format_seen = false;
    let mut native_target = NativeTargetOptions::default();
    let mut msix_certificate = None;
    let mut msix_publisher = None;
    let mut locked = false;
    let mut index = 0usize;
    while index < args.len() {
        match args[index].as_str() {
            "-o" => {
                if output.is_some() {
                    return Err("output path may only be specified once".to_string());
                }
                let Some(path) = args.get(index + 1) else {
                    return Err("'-o' requires an output path".to_string());
                };
                output = Some(PathBuf::from(path));
                index += 2;
            }
            "--mode" => {
                if mode_seen {
                    return Err("build mode may only be specified once".to_string());
                }
                let Some(value) = args.get(index + 1) else {
                    return Err("'--mode' requires debug, profile, or release".to_string());
                };
                mode = BuildMode::parse(value)?;
                mode_seen = true;
                index += 2;
            }
            "--format" => {
                if format_seen {
                    return Err("package format may only be specified once".to_string());
                }
                let Some(value) = args.get(index + 1) else {
                    return Err(
                        "'--format' requires directory, tar.gz, container, systemd, static, or msix"
                            .to_string(),
                    );
                };
                format = PackageFormat::parse(value)?;
                format_seen = true;
                index += 2;
            }
            "--target" => {
                if native_target.triple.is_some() {
                    return Err("native target may only be specified once".to_string());
                }
                let Some(value) = args.get(index + 1) else {
                    return Err("'--target' requires a Clang target triple".to_string());
                };
                native_target.triple = Some(parse_native_target_triple(value)?);
                index += 2;
            }
            "--sysroot" => {
                if native_target.sysroot.is_some() {
                    return Err("native sysroot may only be specified once".to_string());
                }
                let Some(value) = args.get(index + 1) else {
                    return Err("'--sysroot' requires a directory".to_string());
                };
                native_target.sysroot = Some(PathBuf::from(value));
                index += 2;
            }
            "--certificate" => {
                if msix_certificate.is_some() {
                    return Err("MSIX certificate may only be specified once".to_string());
                }
                let Some(path) = args.get(index + 1) else {
                    return Err("'--certificate' requires a certificate path".to_string());
                };
                msix_certificate = Some(PathBuf::from(path));
                index += 2;
            }
            "--publisher" => {
                if msix_publisher.is_some() {
                    return Err("MSIX publisher may only be specified once".to_string());
                }
                let Some(value) = args.get(index + 1) else {
                    return Err("'--publisher' requires an Appx publisher identity".to_string());
                };
                if value.is_empty() || value.contains(['"', '<', '>', '&']) {
                    return Err("'--publisher' must be a non-empty XML-safe identity".to_string());
                }
                msix_publisher = Some(value.clone());
                index += 2;
            }
            "--locked" => {
                if locked {
                    return Err("'--locked' may only be specified once".to_string());
                }
                locked = true;
                index += 1;
            }
            flag => {
                return Err(format!(
                    "unknown package option '{flag}'; expected '-o <path>', '--mode <debug|profile|release>', '--format <directory|tar.gz|container|systemd|static|msix>', '--target <triple>', '--sysroot <directory>', '--certificate <path>', '--publisher <identity>', or '--locked'"
                ));
            }
        }
    }
    if format != PackageFormat::Msix && (msix_certificate.is_some() || msix_publisher.is_some()) {
        return Err("'--certificate' and '--publisher' require '--format msix'".to_string());
    }
    if msix_certificate.is_some() && msix_publisher.is_none() {
        return Err(
            "'--publisher' is required when signing an MSIX with '--certificate'".to_string(),
        );
    }
    Ok(PackageOptions {
        output,
        mode,
        format,
        native_target,
        msix_certificate,
        msix_publisher,
        locked,
    })
}

fn parse_native_target_triple(value: &str) -> Result<String, String> {
    if value.is_empty()
        || !value.contains('-')
        || !value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
    {
        return Err(format!(
            "invalid native target '{value}'; expected a Clang target triple such as x86_64-unknown-linux-gnu"
        ));
    }
    Ok(value.to_string())
}

fn build_options(args: &[String], default_mode: BuildMode) -> Result<BuildOptions, String> {
    let mut output = None;
    let mut reproducibility = None;
    let mut mode = default_mode;
    let mut mode_seen = false;
    let mut native_target = NativeTargetOptions::default();
    let mut locked = false;
    let mut index = 0usize;
    while index < args.len() {
        match args[index].as_str() {
            "-o" => {
                if output.is_some() {
                    return Err("output path may only be specified once".to_string());
                }
                let Some(path) = args.get(index + 1) else {
                    return Err("'-o' requires an output path".to_string());
                };
                output = Some(PathBuf::from(path));
                index += 2;
            }
            "--reproducibility" => {
                if reproducibility.is_some() {
                    return Err(
                        "reproducibility metadata path may only be specified once".to_string()
                    );
                }
                let Some(path) = args.get(index + 1) else {
                    return Err("'--reproducibility' requires an output path".to_string());
                };
                reproducibility = Some(PathBuf::from(path));
                index += 2;
            }
            "--mode" => {
                if mode_seen {
                    return Err("build mode may only be specified once".to_string());
                }
                let Some(value) = args.get(index + 1) else {
                    return Err("'--mode' requires debug, profile, or release".to_string());
                };
                mode = BuildMode::parse(value)?;
                mode_seen = true;
                index += 2;
            }
            "--target" => {
                if native_target.triple.is_some() {
                    return Err("native target may only be specified once".to_string());
                }
                let Some(value) = args.get(index + 1) else {
                    return Err("'--target' requires a Clang target triple".to_string());
                };
                native_target.triple = Some(parse_native_target_triple(value)?);
                index += 2;
            }
            "--sysroot" => {
                if native_target.sysroot.is_some() {
                    return Err("native sysroot may only be specified once".to_string());
                }
                let Some(value) = args.get(index + 1) else {
                    return Err("'--sysroot' requires a directory".to_string());
                };
                native_target.sysroot = Some(PathBuf::from(value));
                index += 2;
            }
            "--locked" => {
                if locked {
                    return Err("'--locked' may only be specified once".to_string());
                }
                locked = true;
                index += 1;
            }
            flag => {
                return Err(format!(
                    "unknown build option '{flag}'; expected '-o <path>', '--reproducibility <path>', '--mode <debug|profile|release>', '--target <triple>', '--sysroot <directory>', or '--locked'"
                ));
            }
        }
    }
    Ok(BuildOptions {
        output,
        reproducibility,
        mode,
        native_target,
        locked,
    })
}

#[derive(Debug)]
struct AndroidToolchain {
    ndk: PathBuf,
    build_tools: PathBuf,
    android_jar: PathBuf,
}

fn android_toolchain(
    manifest: &fluxc::project::PackageManifest,
) -> Result<AndroidToolchain, CliError> {
    let sdk = find_android_sdk()?;
    let ndk = find_android_ndk(&sdk)?;
    let build_tools = find_android_build_tools(&sdk)?;
    let android_jar = find_android_compile_jar(&sdk, manifest.android.target_sdk)?;
    Ok(AndroidToolchain {
        ndk,
        build_tools,
        android_jar,
    })
}

fn find_android_compile_jar(sdk: &Path, target_sdk: u32) -> Result<PathBuf, CliError> {
    let platforms = sdk.join("platforms");
    let entries = fs::read_dir(&platforms).map_err(|error| {
        format!(
            "failed to inspect Android SDK platforms directory '{}': {error}",
            platforms.display()
        )
    })?;
    let mut candidates = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name();
            let api = name
                .to_str()?
                .strip_prefix("android-")?
                .parse::<u32>()
                .ok()?;
            let jar = entry.path().join("android.jar");
            (api >= target_sdk && jar.is_file()).then_some((api, jar))
        })
        .collect::<Vec<_>>();
    candidates.sort_by_key(|(api, _)| *api);
    candidates.pop().map(|(_, jar)| jar).ok_or_else(|| {
        CliError::Message(format!(
            "Android compile platform API {target_sdk} or newer is not installed under '{}'; install an SDK platform at least as new as [android].target_sdk",
            platforms.display()
        ))
    })
}

fn android_staging_dir() -> PathBuf {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    env::temp_dir().join(format!("flux-android-{}-{nonce}", std::process::id()))
}

fn android_native_link_args(manifest: &fluxc::project::PackageManifest) -> Vec<String> {
    manifest
        .native
        .search_paths
        .iter()
        .map(|path| format!("-L{}", path.display()))
        .chain(
            manifest
                .native
                .libraries
                .iter()
                .map(|library| format!("-l{library}")),
        )
        .collect()
}

fn compile_android_native_library(
    c_source: &str,
    manifest: &fluxc::project::PackageManifest,
    mode: BuildMode,
    abi: AndroidAbi,
    ndk: &Path,
    staging: &Path,
) -> Result<PathBuf, CliError> {
    let clang = ndk
        .join("toolchains/llvm/prebuilt/linux-x86_64/bin")
        .join(abi.clang_name(manifest.android.min_sdk));
    if !clang.is_file() {
        return Err(CliError::Message(format!(
            "Android NDK compiler '{}' is unavailable; check min_sdk and NDK installation",
            clang.display()
        )));
    }
    let lib_dir = staging.join("lib").join(abi.name());
    fs::create_dir_all(&lib_dir)
        .map_err(|error| format!("failed to create Android staging directory: {error}"))?;
    let source = staging.join(format!("app-{}.c", abi.name()));
    fs::write(&source, c_source)
        .map_err(|error| format!("failed to write generated Android C: {error}"))?;
    let native_library = lib_dir.join("libflux.so");
    let mut clang_command = Command::new(&clang);
    clang_command
        .args(["-std=c17", "-fwrapv", "-shared", "-fPIC"])
        .args(mode.clang_args())
        .arg(&source)
        .args(android_native_link_args(manifest))
        .args(["-landroid", "-llog", "-Wl,-soname,libflux.so", "-o"])
        .arg(&native_library);
    let native = clang_command
        .output()
        .map_err(|error| format!("failed to launch Android NDK clang: {error}"))?;
    if !native.status.success() {
        return Err(CliError::Message(format!(
            "Android native backend failed for {}:\n{}",
            abi.name(),
            String::from_utf8_lossy(&native.stderr)
        )));
    }
    Ok(native_library)
}

fn android_has_generated_activity(c_source: &str) -> bool {
    c_source.contains("Java_app_flux_runtime_FluxActivity_nativeBuildUi")
}

fn android_has_generated_job_service(c_source: &str) -> bool {
    c_source.contains("flux__android_schedule_background_job(")
        || c_source.contains("flux__android_cancel_background_job(")
}

fn android_has_generated_work_manager_worker(c_source: &str) -> bool {
    c_source.contains("flux__android_enqueue_work(")
        || c_source.contains("flux__android_cancel_work(")
}

fn android_has_generated_background_runner(c_source: &str) -> bool {
    android_has_generated_job_service(c_source)
        || android_has_generated_work_manager_worker(c_source)
}

fn android_has_generated_secure_storage(c_source: &str) -> bool {
    c_source.contains("flux__android_secure_store(")
        || c_source.contains("flux__android_secure_read(")
        || c_source.contains("flux__android_secure_remove(")
}

fn android_has_generated_preferences(c_source: &str) -> bool {
    c_source.contains("flux__preferences_")
}

fn android_has_generated_java(c_source: &str) -> bool {
    android_has_generated_activity(c_source)
        || android_has_generated_background_runner(c_source)
        || android_has_generated_secure_storage(c_source)
        || android_has_generated_preferences(c_source)
}

fn android_background_runner_java_source() -> &'static str {
    r#"package app.flux.runtime;

public final class FluxBackgroundRunner {
    static { System.loadLibrary("flux"); }

    private FluxBackgroundRunner() {}

    public static native void runJob(int jobId);
}
"#
}

fn android_job_service_java_source() -> &'static str {
    r#"package app.flux.runtime;

import android.app.job.JobInfo;
import android.app.job.JobParameters;
import android.app.job.JobScheduler;
import android.app.job.JobService;
import android.content.ComponentName;
import android.content.Context;

public final class FluxJobService extends JobService {
    public static boolean schedule(Context context, long jobId, long delayMs) {
        if (context == null || jobId < 0 || jobId > Integer.MAX_VALUE || delayMs < 0) return false;
        JobScheduler scheduler = (JobScheduler) context.getSystemService(Context.JOB_SCHEDULER_SERVICE);
        if (scheduler == null) return false;
        ComponentName component = new ComponentName(context, FluxJobService.class);
        JobInfo job = new JobInfo.Builder((int) jobId, component)
                .setMinimumLatency(delayMs)
                .build();
        return scheduler.schedule(job) == JobScheduler.RESULT_SUCCESS;
    }

    public static void cancel(Context context, long jobId) {
        if (context == null || jobId < 0 || jobId > Integer.MAX_VALUE) return;
        JobScheduler scheduler = (JobScheduler) context.getSystemService(Context.JOB_SCHEDULER_SERVICE);
        if (scheduler != null) scheduler.cancel((int) jobId);
    }

    @Override
    public boolean onStartJob(JobParameters params) {
        FluxBackgroundRunner.runJob(params.getJobId());
        return false;
    }

    @Override
    public boolean onStopJob(JobParameters params) {
        return false;
    }
}
"#
}

fn android_work_manager_worker_java_source() -> &'static str {
    r#"package app.flux.runtime;

import android.content.Context;
import androidx.work.Configuration;
import androidx.work.Data;
import androidx.work.ExistingWorkPolicy;
import androidx.work.OneTimeWorkRequest;
import androidx.work.WorkManager;
import androidx.work.Worker;
import androidx.work.WorkerParameters;
import java.util.concurrent.TimeUnit;

public final class FluxWorkManagerWorker extends Worker {
    public static final String JOB_ID_KEY = "fluxJobId";
    private static final String WORK_PREFIX = "flux-job-";

    public FluxWorkManagerWorker(Context context, WorkerParameters params) {
        super(context, params);
    }

    private static String uniqueName(long jobId) {
        return WORK_PREFIX + Long.toString(jobId);
    }

    private static WorkManager manager(Context context) {
        try {
            return WorkManager.getInstance(context);
        } catch (IllegalStateException missingInitializer) {
            WorkManager.initialize(context, new Configuration.Builder().build());
            return WorkManager.getInstance(context);
        }
    }

    public static boolean enqueue(Context context, long jobId, long delayMs) {
        if (context == null || jobId < 0 || jobId > Integer.MAX_VALUE || delayMs < 0) return false;
        try {
            Data input = new Data.Builder().putLong(JOB_ID_KEY, jobId).build();
            OneTimeWorkRequest request = new OneTimeWorkRequest.Builder(FluxWorkManagerWorker.class)
                    .setInputData(input)
                    .setInitialDelay(delayMs, TimeUnit.MILLISECONDS)
                    .build();
            manager(context).enqueueUniqueWork(uniqueName(jobId), ExistingWorkPolicy.REPLACE, request);
            return true;
        } catch (RuntimeException error) {
            return false;
        }
    }

    public static void cancel(Context context, long jobId) {
        if (context == null || jobId < 0 || jobId > Integer.MAX_VALUE) return;
        try {
            manager(context).cancelUniqueWork(uniqueName(jobId));
        } catch (RuntimeException ignored) {
        }
    }

    @Override
    public Result doWork() {
        long jobId = getInputData().getLong(JOB_ID_KEY, -1L);
        if (jobId < 0 || jobId > Integer.MAX_VALUE) return Result.failure();
        FluxBackgroundRunner.runJob((int) jobId);
        return Result.success();
    }
}
"#
}

fn android_secure_storage_java_source() -> &'static str {
    r#"package app.flux.runtime;

import android.content.Context;
import android.content.SharedPreferences;
import android.os.Build;
import android.security.keystore.KeyGenParameterSpec;
import android.security.keystore.KeyProperties;
import android.util.Base64;
import java.nio.charset.StandardCharsets;
import java.security.KeyStore;
import javax.crypto.Cipher;
import javax.crypto.KeyGenerator;
import javax.crypto.SecretKey;
import javax.crypto.spec.GCMParameterSpec;

public final class FluxSecureStorage {
    private static final String KEY_ALIAS = "flux.secure.storage.v1";
    private static final String PREFS = "flux_secure_storage";

    private FluxSecureStorage() {}

    private static SecretKey key() throws Exception {
        KeyStore store = KeyStore.getInstance("AndroidKeyStore");
        store.load(null);
        KeyStore.Entry existing = store.getEntry(KEY_ALIAS, null);
        if (existing instanceof KeyStore.SecretKeyEntry) {
            return ((KeyStore.SecretKeyEntry) existing).getSecretKey();
        }
        KeyGenerator generator = KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, "AndroidKeyStore");
        generator.init(new KeyGenParameterSpec.Builder(
                KEY_ALIAS,
                KeyProperties.PURPOSE_ENCRYPT | KeyProperties.PURPOSE_DECRYPT)
                .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
                .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
                .build());
        return generator.generateKey();
    }

    private static SharedPreferences prefs(Context context) {
        return context.getSharedPreferences(PREFS, Context.MODE_PRIVATE);
    }

    public static synchronized boolean put(Context context, String name, String value) {
        if (Build.VERSION.SDK_INT < 23 || context == null || name == null || name.isEmpty() || value == null) return false;
        try {
            Cipher cipher = Cipher.getInstance("AES/GCM/NoPadding");
            cipher.init(Cipher.ENCRYPT_MODE, key());
            byte[] encrypted = cipher.doFinal(value.getBytes(StandardCharsets.UTF_8));
            String encoded = Base64.encodeToString(cipher.getIV(), Base64.NO_WRAP)
                    + ":" + Base64.encodeToString(encrypted, Base64.NO_WRAP);
            return prefs(context).edit().putString(name, encoded).commit();
        } catch (Exception ignored) {
            return false;
        }
    }

    public static synchronized String get(Context context, String name) {
        if (Build.VERSION.SDK_INT < 23 || context == null || name == null || name.isEmpty()) return null;
        try {
            String encoded = prefs(context).getString(name, null);
            if (encoded == null) return null;
            int separator = encoded.indexOf(':');
            if (separator <= 0 || separator == encoded.length() - 1) return null;
            byte[] iv = Base64.decode(encoded.substring(0, separator), Base64.NO_WRAP);
            byte[] encrypted = Base64.decode(encoded.substring(separator + 1), Base64.NO_WRAP);
            Cipher cipher = Cipher.getInstance("AES/GCM/NoPadding");
            cipher.init(Cipher.DECRYPT_MODE, key(), new GCMParameterSpec(128, iv));
            return new String(cipher.doFinal(encrypted), StandardCharsets.UTF_8);
        } catch (Exception ignored) {
            return null;
        }
    }

    public static synchronized boolean remove(Context context, String name) {
        if (Build.VERSION.SDK_INT < 23 || context == null || name == null || name.isEmpty()) return false;
        try {
            return prefs(context).edit().remove(name).commit();
        } catch (RuntimeException ignored) {
            return false;
        }
    }
"#
}

fn android_preferences_java_source() -> &'static str {
    r#"package app.flux.runtime;

import android.content.Context;
import android.content.SharedPreferences;

public final class FluxPreferences {
    private static final String PREFS = "flux_preferences";

    private FluxPreferences() {}

    private static SharedPreferences prefs(Context context) {
        return context.getSharedPreferences(PREFS, Context.MODE_PRIVATE);
    }

    public static synchronized String get(Context context, String key, String fallback) {
        if (context == null || key == null || key.isEmpty() || fallback == null) return fallback;
        return prefs(context).getString(key, fallback);
    }

    public static synchronized boolean set(Context context, String key, String value) {
        if (context == null || key == null || key.isEmpty() || value == null) return false;
        return prefs(context).edit().putString(key, value).commit();
    }

    public static synchronized boolean remove(Context context, String key) {
        if (context == null || key == null || key.isEmpty()) return false;
        return prefs(context).edit().remove(key).commit();
    }
}
"#
}

fn android_activity_java_source(c_source: &str) -> String {
    let source = r#"package app.flux.runtime;

import android.app.Activity;
import android.app.UiModeManager;
import android.content.Context;
import android.content.Intent;
import android.content.res.ColorStateList;
import android.content.res.Configuration;
import android.graphics.Canvas;
import android.graphics.Color;
import android.graphics.ColorFilter;
import android.graphics.DashPathEffect;
import android.graphics.Outline;
import android.graphics.Paint;
import android.graphics.Path;
import android.graphics.PixelFormat;
import android.graphics.RectF;
import android.graphics.Typeface;
import android.graphics.drawable.Drawable;
import android.content.ClipData;
import android.net.Uri;
import android.os.Build;
import android.os.Bundle;
import android.text.Editable;
import android.text.InputFilter;
import android.text.TextUtils;
import android.text.TextWatcher;
import android.text.method.KeyListener;
import android.view.DragEvent;
import android.view.Gravity;
import android.view.KeyEvent;
import android.view.MotionEvent;
import android.view.VelocityTracker;
import android.view.View;
import android.view.ViewOutlineProvider;
import android.view.accessibility.AccessibilityNodeInfo;
import android.view.inputmethod.BaseInputConnection;
import android.view.inputmethod.EditorInfo;
import android.widget.Button;
import android.widget.CompoundButton;
import android.widget.EditText;
import android.widget.ImageView;
import android.widget.TextView;
import java.io.File;
import java.util.HashMap;
import java.util.HashSet;
import java.util.Locale;
import java.util.Map;
import java.util.Set;

public final class FluxActivity extends Activity implements View.OnClickListener, CompoundButton.OnCheckedChangeListener, View.OnFocusChangeListener, View.OnHoverListener, View.OnLongClickListener, View.OnKeyListener, View.OnTouchListener, View.OnDragListener {
    private static final String FLUX_STATE_KEY = "app.flux.runtime.savedState";

    static {
        System.loadLibrary("flux");
    }

    private final Map<Integer, String> textValues = new HashMap<>();
    private final Map<Integer, Integer> selectionStarts = new HashMap<>();
    private final Map<Integer, Integer> selectionEnds = new HashMap<>();
    private final Map<Integer, Integer> composingStarts = new HashMap<>();
    private final Map<Integer, Integer> composingEnds = new HashMap<>();
    private final Map<Integer, KeyListener> editableKeyListeners = new HashMap<>();
    private final Map<Integer, Long> lastTapTimes = new HashMap<>();
    private final Map<Integer, float[]> dragStarts = new HashMap<>();
    private final Map<Integer, Float> scaleStarts = new HashMap<>();
    private final Map<Integer, VelocityTracker> swipeTrackers = new HashMap<>();
    private final Map<Integer, String> contextMenuLabels = new HashMap<>();
    private final Map<Integer, String[]> contextMenuItems = new HashMap<>();
    private final Set<Integer> contextMenuViewIds = new HashSet<>();
    private final Map<Integer, String> dragTexts = new HashMap<>();
    private final Map<String, Integer> shortcutViewIds = new HashMap<>();
    private final Set<String> shortcutTapActions = new HashSet<>();
    private final Set<String> shortcutFocusedOnly = new HashSet<>();

    private static final class FluxAccessibilityMetadata {
        String role;
        String actionLabel;
        String longPressLabel;
        String[] customActionLabels;
    }

    private boolean restoringInput;
    private boolean restoringFocus;
    private boolean restoringCheckedState;
    private int fluxThemeMode;
    private float fluxContrast;
    private native int nativeThemeMode();
    private native String nativeThemeColor(String token);
    private native void nativeCreate(String restoredState);
    private native void nativeBuildUi();
    private native void nativeStart();
    private native void nativeResume();
    private native void nativePause();
    private native void nativeStop();
    private native void nativeLowMemory();
    private native void nativeConfigurationChanged();
    private native String nativeSaveState();
    private native void nativeDestroy();
    private native void nativeOpenUrl(String url);
    private static native void nativeOnClick(int viewId);
    private static native void nativeOnTap(int viewId);
    private static native void nativeOnDoubleTap(int viewId);
    private static native void nativeOnLongPress(int viewId);
    private static native void nativeOnContextMenu(int viewId);
    private static native void nativeOnContextMenuSelect(int viewId);
    private static native void nativeOnContextMenuItemSelect(int viewId, int itemIndex);
    private static native void nativeOnAccessibilityAction(int viewId, int actionIndex);
    private static native void nativeOnDrop(int viewId, String text);
    private static native void nativeOnDrag(int viewId, long offsetX, long offsetY);
    private static native void nativeOnSwipe(int viewId, long velocityX, long velocityY);
    private static native void nativeOnScale(int viewId, long scalePercent);
    private static native void nativeOnChecked(int viewId, boolean checked);
    private static native void nativeOnFocus(int viewId, boolean focused);
    private static native void nativeOnHover(int viewId, boolean hovered);
    private static native void nativeOnKey(int viewId, String key);
    private static native void nativeOnTextChanged(int viewId, String text);
    private static native void nativeOnSubmit(int viewId, String text);
__FLUX_DIALOG_DECLARATIONS__
__FLUX_FRAME_DECLARATIONS__
__FLUX_PICKER_DECLARATIONS__

    private void applyFluxTheme() {
        boolean dark = fluxThemeMode == 2;
        if (fluxThemeMode == 0) {
            int nightMode = getResources().getConfiguration().uiMode & Configuration.UI_MODE_NIGHT_MASK;
            dark = nightMode == Configuration.UI_MODE_NIGHT_YES;
        }
        setTheme(dark
                ? android.R.style.Theme_DeviceDefault_NoActionBar
                : android.R.style.Theme_DeviceDefault_Light_NoActionBar);
    }

    private float readFluxContrast() {
        if (Build.VERSION.SDK_INT < 34) return 0.0f;
        UiModeManager manager = (UiModeManager) getSystemService(UI_MODE_SERVICE);
        return manager == null ? 0.0f : manager.getContrast();
    }

    private boolean isFluxHighContrast() {
        return fluxContrast > 0.0f;
    }

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        fluxThemeMode = nativeThemeMode();
        applyFluxTheme();
        super.onCreate(savedInstanceState);
        fluxContrast = readFluxContrast();
        String restoredState = savedInstanceState == null ? null : savedInstanceState.getString(FLUX_STATE_KEY);
        nativeCreate(restoredState);
        nativeBuildUi();
        dispatchFluxUrl(getIntent());
    }

    private void dispatchFluxUrl(Intent intent) {
        if (intent == null) return;
        Uri data = intent.getData();
        if (data != null) nativeOpenUrl(data.toString());
    }

    @Override
    protected void onNewIntent(Intent intent) {
        super.onNewIntent(intent);
        setIntent(intent);
        dispatchFluxUrl(intent);
    }
__FLUX_DIALOG_METHODS__
__FLUX_FRAME_METHODS__
__FLUX_PICKER_METHODS__

    @Override
    protected void onStart() {
        super.onStart();
        nativeStart();
    }

    @Override
    protected void onResume() {
        super.onResume();
        float nextContrast = readFluxContrast();
        if (Float.compare(nextContrast, fluxContrast) != 0) {
            fluxContrast = nextContrast;
            nativeBuildUi();
        }
        nativeResume();
    }

    @Override
    protected void onPause() {
        nativePause();
        super.onPause();
    }

    @Override
    protected void onStop() {
        nativeStop();
        super.onStop();
    }

    @Override
    public void onLowMemory() {
        nativeLowMemory();
        super.onLowMemory();
    }

    @Override
    public void onConfigurationChanged(Configuration configuration) {
        super.onConfigurationChanged(configuration);
        if (fluxThemeMode == 0) applyFluxTheme();
        nativeConfigurationChanged();
        nativeBuildUi();
    }

    @Override
    protected void onSaveInstanceState(Bundle state) {
        String savedState = nativeSaveState();
        if (savedState != null) state.putString(FLUX_STATE_KEY, savedState);
        super.onSaveInstanceState(state);
    }

    @Override
    protected void onDestroy() {
        nativeDestroy();
        super.onDestroy();
    }

    @Override
    public void onClick(View view) {
        int viewId = view.getId();
        nativeOnClick(viewId);
        nativeOnTap(viewId);
        long now = android.os.SystemClock.uptimeMillis();
        Long previous = lastTapTimes.put(viewId, now);
        if (previous != null && now - previous <= android.view.ViewConfiguration.getDoubleTapTimeout()) {
            lastTapTimes.remove(viewId);
            nativeOnDoubleTap(viewId);
        }
    }

    public void setContextMenuLabel(View view, String label) {
        if (view == null) return;
        int viewId = view.getId();
        if (label == null || label.isEmpty()) contextMenuLabels.remove(viewId);
        else contextMenuLabels.put(viewId, label);
    }

    public void setContextMenuItems(View view, String[] labels) {
        if (view == null) return;
        int viewId = view.getId();
        if (labels == null || labels.length == 0) contextMenuItems.remove(viewId);
        else contextMenuItems.put(viewId, labels.clone());
    }

    public void setContextMenuEnabled(View view, boolean enabled) {
        if (view == null) return;
        int viewId = view.getId();
        if (enabled) contextMenuViewIds.add(viewId);
        else contextMenuViewIds.remove(viewId);
    }

    private boolean showContextMenu(View view) {
        if (view == null) return false;
        int viewId = view.getId();
        String[] labels = contextMenuItems.get(viewId);
        String label = contextMenuLabels.get(viewId);
        if (labels != null && labels.length > 0) {
            android.widget.PopupMenu menu = new android.widget.PopupMenu(this, view);
            for (int index = 0; index < labels.length; index++) {
                menu.getMenu().add(0, index, index, labels[index]);
            }
            menu.setOnMenuItemClickListener(item -> {
                nativeOnContextMenuItemSelect(viewId, item.getItemId());
                return true;
            });
            menu.show();
            return true;
        }
        if (label != null) {
            android.widget.PopupMenu menu = new android.widget.PopupMenu(this, view);
            menu.getMenu().add(label);
            menu.setOnMenuItemClickListener(item -> {
                nativeOnContextMenuSelect(viewId);
                return true;
            });
            menu.show();
            return true;
        }
        return false;
    }

    public void setDragText(View view, String text) {
        if (view == null) return;
        int viewId = view.getId();
        if (text == null || text.isEmpty()) dragTexts.remove(viewId);
        else dragTexts.put(viewId, text);
    }

    @Override
    public boolean onLongClick(View view) {
        int viewId = view.getId();
        String dragText = dragTexts.get(viewId);
        if (dragText != null) {
            ClipData data = ClipData.newPlainText("Flux", dragText);
            View.DragShadowBuilder shadow = new View.DragShadowBuilder(view);
            if (Build.VERSION.SDK_INT >= 24) view.startDragAndDrop(data, shadow, null, 0);
            else view.startDrag(data, shadow, null, 0);
            return true;
        }
        nativeOnLongPress(viewId);
        if (contextMenuViewIds.contains(viewId)) {
            nativeOnContextMenu(viewId);
            showContextMenu(view);
        }
        return true;
    }

    @Override
    public boolean onDrag(View view, DragEvent event) {
        if (event == null) return false;
        switch (event.getAction()) {
            case DragEvent.ACTION_DRAG_STARTED:
                return event.getClipDescription() != null
                        && event.getClipDescription().hasMimeType(android.content.ClipDescription.MIMETYPE_TEXT_PLAIN);
            case DragEvent.ACTION_DROP:
                ClipData data = event.getClipData();
                if (data == null || data.getItemCount() == 0) return false;
                CharSequence text = data.getItemAt(0).coerceToText(this);
                if (text == null) return false;
                nativeOnDrop(view.getId(), text.toString());
                return true;
            case DragEvent.ACTION_DRAG_ENTERED:
            case DragEvent.ACTION_DRAG_LOCATION:
            case DragEvent.ACTION_DRAG_EXITED:
            case DragEvent.ACTION_DRAG_ENDED:
                return true;
            default:
                return false;
        }
    }

    private static float fluxPointerDistance(MotionEvent event) {
        if (event.getPointerCount() < 2) return 0.0f;
        float dx = event.getX(1) - event.getX(0);
        float dy = event.getY(1) - event.getY(0);
        return (float) Math.hypot(dx, dy);
    }

    private void fluxStartSwipe(int viewId, MotionEvent event) {
        VelocityTracker previous = swipeTrackers.remove(viewId);
        if (previous != null) previous.recycle();
        VelocityTracker tracker = VelocityTracker.obtain();
        tracker.addMovement(event);
        swipeTrackers.put(viewId, tracker);
    }

    private void fluxTrackSwipe(int viewId, MotionEvent event) {
        VelocityTracker tracker = swipeTrackers.get(viewId);
        if (tracker != null) tracker.addMovement(event);
    }

    private void fluxFinishSwipe(int viewId, MotionEvent event, boolean dispatch) {
        VelocityTracker tracker = swipeTrackers.remove(viewId);
        if (tracker == null) return;
        tracker.addMovement(event);
        float[] start = dragStarts.get(viewId);
        if (dispatch && start != null) {
            tracker.computeCurrentVelocity(1000);
            float velocityXpx = tracker.getXVelocity();
            float velocityYpx = tracker.getYVelocity();
            float distancePx = (float) Math.hypot(event.getX() - start[0], event.getY() - start[1]);
            android.view.ViewConfiguration config = android.view.ViewConfiguration.get(this);
            if (distancePx >= config.getScaledTouchSlop()
                    && Math.hypot(velocityXpx, velocityYpx) >= config.getScaledMinimumFlingVelocity()) {
                float density = getResources().getDisplayMetrics().density;
                long velocityX = Math.round(velocityXpx / density);
                long velocityY = Math.round(velocityYpx / density);
                nativeOnSwipe(viewId, velocityX, velocityY);
            }
        }
        tracker.recycle();
    }

    @Override
    public boolean onTouch(View view, MotionEvent event) {
        int viewId = view.getId();
        switch (event.getActionMasked()) {
            case MotionEvent.ACTION_DOWN:
                dragStarts.put(viewId, new float[] { event.getX(), event.getY() });
                fluxStartSwipe(viewId, event);
                break;
            case MotionEvent.ACTION_POINTER_DOWN:
                float initialDistance = fluxPointerDistance(event);
                if (initialDistance > 0.0f) scaleStarts.put(viewId, initialDistance);
                break;
            case MotionEvent.ACTION_MOVE:
                fluxTrackSwipe(viewId, event);
                float[] start = dragStarts.get(viewId);
                if (start != null) {
                    float density = getResources().getDisplayMetrics().density;
                    long offsetX = Math.round((event.getX() - start[0]) / density);
                    long offsetY = Math.round((event.getY() - start[1]) / density);
                    nativeOnDrag(viewId, offsetX, offsetY);
                }
                Float scaleStart = scaleStarts.get(viewId);
                if (scaleStart != null && scaleStart > 0.0f && event.getPointerCount() >= 2) {
                    float distance = fluxPointerDistance(event);
                    long scalePercent = Math.round((distance / scaleStart) * 100.0f);
                    nativeOnScale(viewId, scalePercent);
                }
                break;
            case MotionEvent.ACTION_POINTER_UP:
                scaleStarts.remove(viewId);
                break;
            case MotionEvent.ACTION_UP:
                fluxFinishSwipe(viewId, event, true);
                dragStarts.remove(viewId);
                scaleStarts.remove(viewId);
                break;
            case MotionEvent.ACTION_CANCEL:
                fluxFinishSwipe(viewId, event, false);
                dragStarts.remove(viewId);
                scaleStarts.remove(viewId);
                break;
            default:
                break;
        }
        return false;
    }

    @Override
    public void onCheckedChanged(CompoundButton button, boolean checked) {
        if (!restoringCheckedState) nativeOnChecked(button.getId(), checked);
    }

    @Override
    public void setContentView(View view) {
        View current = getCurrentFocus();
        int previousFocusId = current == null ? View.NO_ID : current.getId();
        restoringFocus = true;
        try {
            super.setContentView(view);
            if (previousFocusId != View.NO_ID) {
                View replacement = view.findViewById(previousFocusId);
                if (replacement != null && replacement.isFocusable()) replacement.requestFocus();
            }
        } finally {
            restoringFocus = false;
        }
    }

    @Override
    public void onFocusChange(View view, boolean focused) {
        if (!restoringFocus) nativeOnFocus(view.getId(), focused);
    }

    @Override
    public boolean onHover(View view, MotionEvent event) {
        if (event.getActionMasked() == MotionEvent.ACTION_HOVER_ENTER) nativeOnHover(view.getId(), true);
        else if (event.getActionMasked() == MotionEvent.ACTION_HOVER_EXIT) nativeOnHover(view.getId(), false);
        return false;
    }

    private static String fluxKeyName(int keyCode, KeyEvent event) {
        switch (keyCode) {
            case KeyEvent.KEYCODE_ENTER:
            case KeyEvent.KEYCODE_NUMPAD_ENTER: return "Enter";
            case KeyEvent.KEYCODE_ESCAPE: return "Escape";
            case KeyEvent.KEYCODE_TAB: return "Tab";
            case KeyEvent.KEYCODE_DEL: return "Backspace";
            case KeyEvent.KEYCODE_FORWARD_DEL: return "Delete";
            case KeyEvent.KEYCODE_DPAD_LEFT: return "ArrowLeft";
            case KeyEvent.KEYCODE_DPAD_RIGHT: return "ArrowRight";
            case KeyEvent.KEYCODE_DPAD_UP: return "ArrowUp";
            case KeyEvent.KEYCODE_DPAD_DOWN: return "ArrowDown";
            case KeyEvent.KEYCODE_MOVE_HOME: return "Home";
            case KeyEvent.KEYCODE_MOVE_END: return "End";
            case KeyEvent.KEYCODE_PAGE_UP: return "PageUp";
            case KeyEvent.KEYCODE_PAGE_DOWN: return "PageDown";
            default:
                int codePoint = event.getUnicodeChar();
                if (codePoint > 0 && !Character.isISOControl(codePoint)) {
                    return new String(Character.toChars(codePoint));
                }
                String fallback = KeyEvent.keyCodeToString(keyCode);
                return fallback.startsWith("KEYCODE_") ? fallback.substring(8) : fallback;
        }
    }

    @Override
    public boolean onKey(View view, int keyCode, KeyEvent event) {
        if (event.getAction() == KeyEvent.ACTION_DOWN) nativeOnKey(view.getId(), fluxKeyName(keyCode, event));
        return false;
    }

    public void registerShortcut(View view, String shortcut, boolean tapAction, boolean focusedOnly) {
        if (view == null || shortcut == null) return;
        shortcutViewIds.put(shortcut, view.getId());
        if (tapAction) shortcutTapActions.add(shortcut);
        else shortcutTapActions.remove(shortcut);
        if (focusedOnly) shortcutFocusedOnly.add(shortcut);
        else shortcutFocusedOnly.remove(shortcut);
    }

    private static String fluxShortcutName(KeyEvent event) {
        if (event.getAction() != KeyEvent.ACTION_DOWN || event.getRepeatCount() != 0) return null;
        String key;
        switch (event.getKeyCode()) {
            case KeyEvent.KEYCODE_ENTER:
            case KeyEvent.KEYCODE_NUMPAD_ENTER: key = "Enter"; break;
            case KeyEvent.KEYCODE_SPACE: key = "Space"; break;
            case KeyEvent.KEYCODE_TAB: key = "Tab"; break;
            case KeyEvent.KEYCODE_ESCAPE: key = "Escape"; break;
            case KeyEvent.KEYCODE_FORWARD_DEL: key = "Delete"; break;
            case KeyEvent.KEYCODE_DPAD_UP: key = "Up"; break;
            case KeyEvent.KEYCODE_DPAD_DOWN: key = "Down"; break;
            case KeyEvent.KEYCODE_DPAD_LEFT: key = "Left"; break;
            case KeyEvent.KEYCODE_DPAD_RIGHT: key = "Right"; break;
            default:
                int keyCode = event.getKeyCode();
                if (keyCode >= KeyEvent.KEYCODE_A && keyCode <= KeyEvent.KEYCODE_Z) {
                    key = Character.toString((char)('A' + keyCode - KeyEvent.KEYCODE_A));
                } else if (keyCode >= KeyEvent.KEYCODE_0 && keyCode <= KeyEvent.KEYCODE_9) {
                    key = Character.toString((char)('0' + keyCode - KeyEvent.KEYCODE_0));
                } else {
                    return null;
                }
        }
        StringBuilder shortcut = new StringBuilder();
        if (event.isCtrlPressed()) shortcut.append("Ctrl+");
        if (event.isShiftPressed()) shortcut.append("Shift+");
        if (event.isAltPressed()) shortcut.append("Alt+");
        if (shortcut.length() == 0) return null;
        return shortcut.append(key).toString();
    }

    @Override
    public boolean dispatchKeyEvent(KeyEvent event) {
        if (event.getAction() == KeyEvent.ACTION_DOWN && event.getRepeatCount() == 0
                && (event.getKeyCode() == KeyEvent.KEYCODE_MENU
                    || (event.getKeyCode() == KeyEvent.KEYCODE_F10 && event.isShiftPressed()))) {
            View focused = getCurrentFocus();
            if (focused != null && contextMenuViewIds.contains(focused.getId())) {
                nativeOnContextMenu(focused.getId());
                showContextMenu(focused);
                return true;
            }
        }
        String shortcut = fluxShortcutName(event);
        Integer viewId = shortcut == null ? null : shortcutViewIds.get(shortcut);
        if (viewId != null) {
            View focused = getCurrentFocus();
            if (shortcutFocusedOnly.contains(shortcut) && (focused == null || focused.getId() != viewId)) {
                return super.dispatchKeyEvent(event);
            }
            if (shortcutTapActions.contains(shortcut)) nativeOnTap(viewId);
            else nativeOnClick(viewId);
            return true;
        }
        return super.dispatchKeyEvent(event);
    }

    public static final class FluxEditText extends EditText {
        public FluxEditText(Context context) {
            super(context);
        }

        @Override
        protected void onSelectionChanged(int start, int end) {
            super.onSelectionChanged(start, end);
            Context context = getContext();
            if (context instanceof FluxActivity) {
                ((FluxActivity)context).rememberSelection(getId(), start, end);
            }
        }
    }

    private void rememberSelection(int viewId, int start, int end) {
        if (restoringInput || viewId == View.NO_ID) return;
        selectionStarts.put(viewId, start);
        selectionEnds.put(viewId, end);
    }

    public void restoreTextInput(EditText view, int viewId, String fallback) {
        String saved = textValues.get(viewId);
        String value = saved == null ? fallback : saved;
        restoringInput = true;
        try {
            view.setId(viewId);
            view.setText(value);
            int length = view.getText().length();
            int start = Math.max(0, Math.min(length, selectionStarts.getOrDefault(viewId, length)));
            int end = Math.max(start, Math.min(length, selectionEnds.getOrDefault(viewId, start)));
            view.setSelection(start, end);
            Integer composingStart = composingStarts.get(viewId);
            Integer composingEnd = composingEnds.get(viewId);
            if (composingStart != null && composingEnd != null
                    && composingStart >= 0 && composingEnd > composingStart && composingEnd <= length) {
                new BaseInputConnection(view, true).setComposingRegion(composingStart, composingEnd);
            }
        } finally {
            restoringInput = false;
        }
    }

    public void updateTextInputValue(EditText view, String value) {
        if (value == null) value = "";
        String current = view.getText().toString();
        if (current.equals(value)) return;
        int viewId = view.getId();
        int start = view.getSelectionStart();
        int end = view.getSelectionEnd();
        restoringInput = true;
        try {
            view.setText(value);
            int length = view.getText().length();
            int restoredStart = start < 0 ? length : Math.max(0, Math.min(length, start));
            int restoredEnd = end < 0 ? restoredStart : Math.max(restoredStart, Math.min(length, end));
            view.setSelection(restoredStart, restoredEnd);
            String applied = view.getText().toString();
            textValues.put(viewId, applied);
            selectionStarts.put(viewId, restoredStart);
            selectionEnds.put(viewId, restoredEnd);
            composingStarts.remove(viewId);
            composingEnds.remove(viewId);
        } finally {
            restoringInput = false;
        }
    }

    public void setMaxLength(EditText view, int maxLength) {
        view.setFilters(maxLength == 0
            ? new InputFilter[0]
            : new InputFilter[] { new InputFilter.LengthFilter(maxLength) });
        CharSequence current = view.getText();
        if (maxLength > 0 && current.length() > maxLength) {
            int end = maxLength;
            if (end > 0 && end < current.length()
                    && Character.isHighSurrogate(current.charAt(end - 1))
                    && Character.isLowSurrogate(current.charAt(end))) {
                end--;
            }
            updateTextInputValue(view, current.subSequence(0, end).toString());
        }
    }

    public void setInputTypePreservingSelection(EditText view, int inputType) {
        int start = view.getSelectionStart();
        int end = view.getSelectionEnd();
        int composingStart = BaseInputConnection.getComposingSpanStart(view.getText());
        int composingEnd = BaseInputConnection.getComposingSpanEnd(view.getText());
        view.setInputType(inputType);
        int length = view.getText().length();
        if (start >= 0 && end >= 0) {
            int restoredStart = Math.max(0, Math.min(length, start));
            int restoredEnd = Math.max(restoredStart, Math.min(length, end));
            view.setSelection(restoredStart, restoredEnd);
        }
        if (composingStart >= 0 && composingEnd > composingStart && composingEnd <= length) {
            new BaseInputConnection(view, true).setComposingRegion(composingStart, composingEnd);
        }
    }

    public void configureTextInput(EditText view, int inputType, boolean multiline, boolean readOnly) {
        int viewId = view.getId();
        KeyListener editable = editableKeyListeners.get(viewId);
        if (editable == null && view.getKeyListener() != null) {
            editable = view.getKeyListener();
            editableKeyListeners.put(viewId, editable);
        }
        if (view.getKeyListener() == null && editable != null) view.setKeyListener(editable);
        view.setTextIsSelectable(false);
        view.setSingleLine(!multiline);
        setInputTypePreservingSelection(view, inputType);
        if (view.getKeyListener() != null) editableKeyListeners.put(viewId, view.getKeyListener());
        if (readOnly) {
            view.setKeyListener(null);
            view.setTextIsSelectable(true);
        }
    }

    public void setCheckedSilently(CompoundButton button, boolean checked) {
        restoringCheckedState = true;
        try {
            button.setChecked(checked);
        } finally {
            restoringCheckedState = false;
        }
    }

    private boolean isFluxDarkTheme() {
        if (fluxThemeMode == 2) return true;
        if (fluxThemeMode == 1) return false;
        int nightMode = getResources().getConfiguration().uiMode & Configuration.UI_MODE_NIGHT_MASK;
        return nightMode == Configuration.UI_MODE_NIGHT_YES;
    }

    private int parseFluxColor(String value) {
        String custom = nativeThemeColor(value);
        if (custom != null) value = custom;
        boolean dark = isFluxDarkTheme();
        boolean highContrast = custom == null && isFluxHighContrast();
        switch (value) {
            case "surface": return highContrast ? (dark ? 0xFF000000 : 0xFFFFFFFF) : (dark ? 0xFF0F172A : 0xFFF8FAFC);
            case "surfaceRaised": return highContrast ? (dark ? 0xFF111111 : 0xFFFFFFFF) : (dark ? 0xFF1E293B : 0xFFFFFFFF);
            case "text": return highContrast ? (dark ? 0xFFFFFFFF : 0xFF000000) : (dark ? 0xFFF8FAFC : 0xFF0F172A);
            case "textMuted": return highContrast ? (dark ? 0xFFE2E8F0 : 0xFF334155) : (dark ? 0xFF94A3B8 : 0xFF64748B);
            case "accent": return highContrast ? (dark ? 0xFFA5B4FC : 0xFF3730A3) : (dark ? 0xFF818CF8 : 0xFF4F46E5);
            case "onAccent": return highContrast ? (dark ? 0xFF000000 : 0xFFFFFFFF) : (dark ? 0xFF0F172A : 0xFFFFFFFF);
            case "outline": return highContrast ? (dark ? 0xFFE2E8F0 : 0xFF334155) : (dark ? 0xFF475569 : 0xFFCBD5E1);
            case "danger": return highContrast ? (dark ? 0xFFFCA5A5 : 0xFF991B1B) : (dark ? 0xFFF87171 : 0xFFDC2626);
            case "success": return highContrast ? (dark ? 0xFF86EFAC : 0xFF166534) : (dark ? 0xFF4ADE80 : 0xFF16A34A);
            case "warning": return highContrast ? (dark ? 0xFFFDE047 : 0xFF92400E) : (dark ? 0xFFFBBF24 : 0xFFD97706);
            case "shadow": return highContrast ? (dark ? 0x99000000 : 0x66000000) : (dark ? 0x66000000 : 0x33000000);
            case "transparent": return 0x00000000;
            default:
                if (value.length() == 9 && value.charAt(0) == '#') {
                    value = String.valueOf('#') + value.substring(7, 9) + value.substring(1, 7);
                }
                return Color.parseColor(value);
        }
    }

    private final class FluxStyleDrawable extends Drawable {
        private Integer background;
        private Integer borderTop;
        private Integer borderEnd;
        private Integer borderBottom;
        private Integer borderStart;
        private int borderTopWidth;
        private int borderEndWidth;
        private int borderBottomWidth;
        private int borderStartWidth;
        private final float[] radii;
        private String borderStyle;
        private Integer shadowColor;
        private float shadowBlur;
        private float shadowOffsetX;
        private float shadowOffsetY;
        private final Paint paint = new Paint(Paint.ANTI_ALIAS_FLAG);
        private int alpha = 255;
        private ColorFilter colorFilter;

        FluxStyleDrawable(
                String background,
                String borderTop,
                String borderEnd,
                String borderBottom,
                String borderStart,
                int borderTopWidth,
                int borderEndWidth,
                int borderBottomWidth,
                int borderStartWidth,
                float topLeft,
                float topRight,
                float bottomRight,
                float bottomLeft,
                String borderStyle,
                String shadowColor,
                float shadowBlur,
                float shadowOffsetX,
                float shadowOffsetY) {
            this.background = background == null ? null : parseFluxColor(background);
            this.borderTop = borderTop == null ? null : parseFluxColor(borderTop);
            this.borderEnd = borderEnd == null ? null : parseFluxColor(borderEnd);
            this.borderBottom = borderBottom == null ? null : parseFluxColor(borderBottom);
            this.borderStart = borderStart == null ? null : parseFluxColor(borderStart);
            this.borderTopWidth = Math.max(0, borderTopWidth);
            this.borderEndWidth = Math.max(0, borderEndWidth);
            this.borderBottomWidth = Math.max(0, borderBottomWidth);
            this.borderStartWidth = Math.max(0, borderStartWidth);
            this.radii = new float[] {
                Math.max(0.0f, topLeft), Math.max(0.0f, topLeft),
                Math.max(0.0f, topRight), Math.max(0.0f, topRight),
                Math.max(0.0f, bottomRight), Math.max(0.0f, bottomRight),
                Math.max(0.0f, bottomLeft), Math.max(0.0f, bottomLeft)
            };
            this.borderStyle = borderStyle == null ? "solid" : borderStyle;
            this.shadowColor = shadowColor == null ? null : parseFluxColor(shadowColor);
            this.shadowBlur = Math.max(0.0f, shadowBlur);
            this.shadowOffsetX = shadowOffsetX;
            this.shadowOffsetY = shadowOffsetY;
        }

        private void preparePaint(int color, Paint.Style style) {
            paint.reset();
            paint.setAntiAlias(true);
            paint.setStyle(style);
            paint.setColor(color);
            paint.setAlpha(alpha);
            paint.setColorFilter(colorFilter);
        }

        private void prepareBorderPaint(int color, float width) {
            preparePaint(color, Paint.Style.STROKE);
            paint.setStrokeWidth(width);
            paint.setStrokeCap(Paint.Cap.BUTT);
            paint.setStrokeJoin(Paint.Join.ROUND);
            if ("dashed".equals(borderStyle)) {
                paint.setPathEffect(new DashPathEffect(new float[] {
                    Math.max(width * 3.0f, 1.0f), Math.max(width * 2.0f, 1.0f)
                }, 0.0f));
            } else if ("dotted".equals(borderStyle)) {
                paint.setStrokeCap(Paint.Cap.ROUND);
                paint.setPathEffect(new DashPathEffect(new float[] {
                    Math.max(width * 0.1f, 0.1f), Math.max(width * 2.0f, 1.0f)
                }, 0.0f));
            }
        }

        private Path roundedPath(RectF rect, float inset) {
            RectF pathRect = new RectF(rect);
            if (inset > 0.0f) pathRect.inset(inset, inset);
            Path path = new Path();
            if (pathRect.isEmpty()) return path;
            float[] pathRadii = new float[8];
            for (int index = 0; index < radii.length; index++) {
                pathRadii[index] = Math.max(0.0f, radii[index] - inset);
            }
            path.addRoundRect(pathRect, pathRadii, Path.Direction.CW);
            return path;
        }

        private float safeInset(RectF rect, float inset) {
            float limit = Math.max(0.0f, Math.min(rect.width(), rect.height()) / 2.0f - 0.5f);
            return Math.max(0.0f, Math.min(inset, limit));
        }

        private boolean hasUniformBorder() {
            if (borderTop == null || borderEnd == null || borderBottom == null || borderStart == null) return false;
            return borderTop.equals(borderEnd)
                    && borderTop.equals(borderBottom)
                    && borderTop.equals(borderStart)
                    && borderTopWidth == borderEndWidth
                    && borderTopWidth == borderBottomWidth
                    && borderTopWidth == borderStartWidth;
        }

        private void drawRoundedStroke(Canvas canvas, RectF rect, int color, float width, float centerInset) {
            if (width <= 0.0f || "none".equals(borderStyle)) return;
            float inset = safeInset(rect, centerInset);
            Path strokePath = roundedPath(rect, inset);
            if (strokePath.isEmpty()) return;
            prepareBorderPaint(color, width);
            canvas.drawPath(strokePath, paint);
        }

        private Path sideClip(RectF rect, int side) {
            float innerLeft = Math.min(rect.right, rect.left + Math.max(0, borderStartWidth));
            float innerTop = Math.min(rect.bottom, rect.top + Math.max(0, borderTopWidth));
            float innerRight = Math.max(rect.left, rect.right - Math.max(0, borderEndWidth));
            float innerBottom = Math.max(rect.top, rect.bottom - Math.max(0, borderBottomWidth));
            Path clip = new Path();
            if (side == 0) {
                clip.moveTo(rect.left, rect.top);
                clip.lineTo(rect.right, rect.top);
                clip.lineTo(innerRight, innerTop);
                clip.lineTo(innerLeft, innerTop);
            } else if (side == 1) {
                clip.moveTo(rect.right, rect.top);
                clip.lineTo(rect.right, rect.bottom);
                clip.lineTo(innerRight, innerBottom);
                clip.lineTo(innerRight, innerTop);
            } else if (side == 2) {
                clip.moveTo(rect.right, rect.bottom);
                clip.lineTo(rect.left, rect.bottom);
                clip.lineTo(innerLeft, innerBottom);
                clip.lineTo(innerRight, innerBottom);
            } else {
                clip.moveTo(rect.left, rect.bottom);
                clip.lineTo(rect.left, rect.top);
                clip.lineTo(innerLeft, innerTop);
                clip.lineTo(innerLeft, innerBottom);
            }
            clip.close();
            return clip;
        }

        private void drawBorderSide(Canvas canvas, RectF rect, int side, int color, int width) {
            if (width <= 0 || "none".equals(borderStyle)) return;
            int save = canvas.save();
            canvas.clipPath(sideClip(rect, side));
            if ("double".equals(borderStyle) && width >= 3) {
                float line = Math.max(1.0f, width / 3.0f);
                drawRoundedStroke(canvas, rect, color, line, line / 2.0f);
                drawRoundedStroke(canvas, rect, color, line, width - line / 2.0f);
            } else {
                drawRoundedStroke(canvas, rect, color, width, width / 2.0f);
            }
            canvas.restoreToCount(save);
        }

        private void drawBorder(Canvas canvas, RectF rect) {
            if ("none".equals(borderStyle)) return;
            if (hasUniformBorder()) {
                int width = borderTopWidth;
                if (width <= 0) return;
                if ("double".equals(borderStyle) && width >= 3) {
                    float line = Math.max(1.0f, width / 3.0f);
                    drawRoundedStroke(canvas, rect, borderTop, line, line / 2.0f);
                    drawRoundedStroke(canvas, rect, borderTop, line, width - line / 2.0f);
                } else {
                    drawRoundedStroke(canvas, rect, borderTop, width, width / 2.0f);
                }
                return;
            }
            if (borderTop != null) drawBorderSide(canvas, rect, 0, borderTop, borderTopWidth);
            if (borderEnd != null) drawBorderSide(canvas, rect, 1, borderEnd, borderEndWidth);
            if (borderBottom != null) drawBorderSide(canvas, rect, 2, borderBottom, borderBottomWidth);
            if (borderStart != null) drawBorderSide(canvas, rect, 3, borderStart, borderStartWidth);
        }

        boolean hasShadow() {
            return shadowColor != null
                    && (shadowBlur > 0.0f || shadowOffsetX != 0.0f || shadowOffsetY != 0.0f);
        }

        float shadowElevation() {
            float offset = (float)Math.hypot(shadowOffsetX, shadowOffsetY);
            return hasShadow() ? Math.max(1.0f, shadowBlur * 0.65f + offset * 0.35f) : 0.0f;
        }

        void populateOutline(Outline outline) {
            RectF rect = new RectF(getBounds());
            if (rect.isEmpty()) {
                outline.setEmpty();
                return;
            }
            boolean uniformRadius = Float.compare(radii[0], radii[2]) == 0
                    && Float.compare(radii[0], radii[4]) == 0
                    && Float.compare(radii[0], radii[6]) == 0;
            if (uniformRadius) {
                float radius = Math.min(radii[0], Math.min(rect.width(), rect.height()) / 2.0f);
                outline.setRoundRect(getBounds(), Math.max(0.0f, radius));
            } else {
                Path path = roundedPath(rect, 0.0f);
                if (Build.VERSION.SDK_INT >= 30) outline.setPath(path);
                else outline.setConvexPath(path);
            }
            float outlineAlpha = background == null ? 1.0f : Color.alpha(background) / 255.0f;
            outline.setAlpha(Math.max(0.01f, outlineAlpha));
        }

        @Override
        public void draw(Canvas canvas) {
            RectF rect = new RectF(getBounds());
            if (rect.isEmpty()) return;
            Path shape = roundedPath(rect, 0.0f);
            if (background != null) {
                preparePaint(background, Paint.Style.FILL);
                canvas.drawPath(shape, paint);
            }
            drawBorder(canvas, rect);
        }

        void setBackground(String background) {
            this.background = background == null ? null : parseFluxColor(background);
            invalidateSelf();
        }

        void setBorderColors(String top, String end, String bottom, String start) {
            this.borderTop = top == null ? null : parseFluxColor(top);
            this.borderEnd = end == null ? null : parseFluxColor(end);
            this.borderBottom = bottom == null ? null : parseFluxColor(bottom);
            this.borderStart = start == null ? null : parseFluxColor(start);
            invalidateSelf();
        }

        void setBorderWidths(int top, int end, int bottom, int start) {
            this.borderTopWidth = Math.max(0, top);
            this.borderEndWidth = Math.max(0, end);
            this.borderBottomWidth = Math.max(0, bottom);
            this.borderStartWidth = Math.max(0, start);
            invalidateSelf();
        }

        void setBorderStyle(String style) {
            this.borderStyle = style == null ? "solid" : style;
            invalidateSelf();
        }

        void setRadii(float topLeft, float topRight, float bottomRight, float bottomLeft) {
            radii[0] = radii[1] = Math.max(0.0f, topLeft);
            radii[2] = radii[3] = Math.max(0.0f, topRight);
            radii[4] = radii[5] = Math.max(0.0f, bottomRight);
            radii[6] = radii[7] = Math.max(0.0f, bottomLeft);
            invalidateSelf();
        }

        void setShadow(String color, float blur, float offsetX, float offsetY) {
            this.shadowColor = color == null ? null : parseFluxColor(color);
            this.shadowBlur = Math.max(0.0f, blur);
            this.shadowOffsetX = offsetX;
            this.shadowOffsetY = offsetY;
            invalidateSelf();
        }

        @Override
        public void setAlpha(int alpha) {
            this.alpha = Math.max(0, Math.min(255, alpha));
            invalidateSelf();
        }

        @Override
        public void setColorFilter(ColorFilter colorFilter) {
            this.colorFilter = colorFilter;
            invalidateSelf();
        }

        @Override
        public int getOpacity() {
            return PixelFormat.TRANSLUCENT;
        }
    }

    private final ViewOutlineProvider fluxShapeOutlineProvider = new ViewOutlineProvider() {
        @Override
        public void getOutline(View view, Outline outline) {
            Drawable drawable = view.getBackground();
            if (drawable instanceof FluxStyleDrawable) {
                ((FluxStyleDrawable)drawable).populateOutline(outline);
            } else {
                outline.setRect(0, 0, view.getWidth(), view.getHeight());
            }
        }
    };

    private void syncFluxOutline(View view) {
        view.setOutlineProvider(fluxShapeOutlineProvider);
        view.invalidateOutline();
    }

    private void applyFluxShadow(View view, FluxStyleDrawable drawable) {
        syncFluxOutline(view);
        if (!drawable.hasShadow()) {
            view.setElevation(0.0f);
            return;
        }
        view.setElevation(drawable.shadowElevation());
        if (Build.VERSION.SDK_INT >= 28 && drawable.shadowColor != null) {
            view.setOutlineAmbientShadowColor(drawable.shadowColor);
            view.setOutlineSpotShadowColor(drawable.shadowColor);
        }
    }

    public void styleViewClip(View view, boolean clip) {
        syncFluxOutline(view);
        view.setClipToOutline(clip);
    }

    public void styleView(
            View view,
            String background,
            String borderTop,
            String borderEnd,
            String borderBottom,
            String borderStart,
            int borderTopWidth,
            int borderEndWidth,
            int borderBottomWidth,
            int borderStartWidth,
            float topLeft,
            float topRight,
            float bottomRight,
            float bottomLeft,
            String borderStyle,
            String shadowColor,
            float shadowBlur,
            float shadowOffsetX,
            float shadowOffsetY) {
        if (background == null
                && borderTop == null && borderEnd == null && borderBottom == null && borderStart == null
                && topLeft <= 0 && topRight <= 0 && bottomRight <= 0 && bottomLeft <= 0
                && shadowColor == null) return;
        FluxStyleDrawable drawable = new FluxStyleDrawable(
                background, borderTop, borderEnd, borderBottom, borderStart,
                borderTopWidth, borderEndWidth, borderBottomWidth, borderStartWidth,
                topLeft, topRight, bottomRight, bottomLeft, borderStyle,
                shadowColor, shadowBlur, shadowOffsetX, shadowOffsetY);
        view.setBackgroundTintList(null);
        view.setBackground(drawable);
        applyFluxShadow(view, drawable);
    }

    public void styleViewBackground(View view, String background) {
        Drawable drawable = view.getBackground();
        if (drawable instanceof FluxStyleDrawable) {
            ((FluxStyleDrawable)drawable).setBackground(background);
            syncFluxOutline(view);
            return;
        }
        styleView(view, background, null, null, null, null, 0, 0, 0, 0,
                0.0f, 0.0f, 0.0f, 0.0f, "none", null, 0.0f, 0.0f, 0.0f);
    }

    public void styleViewBorderColors(View view, String top, String end, String bottom, String start) {
        Drawable drawable = view.getBackground();
        if (drawable instanceof FluxStyleDrawable) {
            ((FluxStyleDrawable)drawable).setBorderColors(top, end, bottom, start);
        }
    }

    public void styleViewBorderWidths(View view, int top, int end, int bottom, int start) {
        Drawable drawable = view.getBackground();
        if (drawable instanceof FluxStyleDrawable) {
            ((FluxStyleDrawable)drawable).setBorderWidths(top, end, bottom, start);
        }
    }

    public void styleViewBorderStyle(View view, String style) {
        Drawable drawable = view.getBackground();
        if (drawable instanceof FluxStyleDrawable) {
            ((FluxStyleDrawable)drawable).setBorderStyle(style);
        }
    }

    public void styleViewRadii(View view, float topLeft, float topRight, float bottomRight, float bottomLeft) {
        Drawable drawable = view.getBackground();
        if (drawable instanceof FluxStyleDrawable) {
            ((FluxStyleDrawable)drawable).setRadii(topLeft, topRight, bottomRight, bottomLeft);
            syncFluxOutline(view);
        }
    }

    public void styleViewShadow(View view, String color, float blur, float offsetX, float offsetY) {
        Drawable drawable = view.getBackground();
        if (drawable instanceof FluxStyleDrawable) {
            FluxStyleDrawable fluxDrawable = (FluxStyleDrawable)drawable;
            fluxDrawable.setShadow(color, blur, offsetX, offsetY);
            applyFluxShadow(view, fluxDrawable);
        }
    }


    private static int withAlpha(int color, int alpha) {
        return Color.argb(alpha, Color.red(color), Color.green(color), Color.blue(color));
    }

    public void styleRoot(View view) {
        view.setBackgroundColor(parseFluxColor("surface"));
    }

    public void stylePresentationState(View view, String status) {
        if ("loading".equals(status)) {
            view.setAlpha(0.68f);
        } else if ("empty".equals(status)) {
            if (view instanceof TextView) ((TextView)view).setTextColor(parseFluxColor("textMuted"));
        } else if ("error".equals(status)) {
            if (view instanceof TextView) ((TextView)view).setTextColor(parseFluxColor("danger"));
        }
    }

    private void applyFluxTextLocales(TextView view) {
        if (Build.VERSION.SDK_INT >= 24) {
            view.setTextLocales(getResources().getConfiguration().getLocales());
            if (view instanceof EditText) {
                ((EditText)view).setImeHintLocales(getResources().getConfiguration().getLocales());
            }
        } else {
            view.setTextLocale(Locale.getDefault());
        }
    }

    public void styleButton(Button view, boolean primary) {
        applyFluxTextLocales(view);
        view.setAllCaps(false);
        int background = parseFluxColor(primary ? "accent" : "surfaceRaised");
        int label = parseFluxColor(primary ? "onAccent" : "text");
        int[][] states = new int[][] {
            new int[] { -android.R.attr.state_enabled },
            new int[] { android.R.attr.state_pressed },
            new int[] {}
        };
        int pressed = isFluxDarkTheme()
                ? Color.rgb(Math.min(255, Color.red(background) + 16), Math.min(255, Color.green(background) + 16), Math.min(255, Color.blue(background) + 16))
                : Color.rgb(Math.max(0, Color.red(background) - 16), Math.max(0, Color.green(background) - 16), Math.max(0, Color.blue(background) - 16));
        view.setBackgroundTintList(new ColorStateList(states, new int[] { withAlpha(background, 96), pressed, background }));
        view.setTextColor(new ColorStateList(states, new int[] { withAlpha(label, 144), label, label }));
        view.setStateListAnimator(null);
        view.setElevation(0.0f);
    }

    public void refreshButtonPrimary(Button view, boolean primary, boolean explicitBackground) {
        applyFluxTextLocales(view);
        int background = parseFluxColor(primary ? "accent" : "surfaceRaised");
        int label = parseFluxColor(primary ? "onAccent" : "text");
        int[][] states = new int[][] {
            new int[] { -android.R.attr.state_enabled },
            new int[] { android.R.attr.state_pressed },
            new int[] {}
        };
        int pressed = isFluxDarkTheme()
                ? Color.rgb(Math.min(255, Color.red(background) + 16), Math.min(255, Color.green(background) + 16), Math.min(255, Color.blue(background) + 16))
                : Color.rgb(Math.max(0, Color.red(background) - 16), Math.max(0, Color.green(background) - 16), Math.max(0, Color.blue(background) - 16));
        Drawable drawable = view.getBackground();
        if (drawable instanceof FluxStyleDrawable) {
            view.setBackgroundTintList(null);
            if (!explicitBackground) {
                ((FluxStyleDrawable)drawable).setBackground(primary ? "accent" : "surfaceRaised");
            }
        } else {
            view.setBackgroundTintList(new ColorStateList(states, new int[] { withAlpha(background, 96), pressed, background }));
        }
        view.setTextColor(new ColorStateList(states, new int[] { withAlpha(label, 144), label, label }));
        view.setStateListAnimator(null);
        view.setElevation(0.0f);
    }

    public void styleTextInput(EditText view, String validationState) {
        applyFluxTextLocales(view);
        int accent = parseFluxColor("accent");
        int outline = parseFluxColor("outline");
        int semantic = outline;
        boolean hasValidation = true;
        if ("error".equals(validationState)) semantic = parseFluxColor("danger");
        else if ("success".equals(validationState)) semantic = parseFluxColor("success");
        else if ("warning".equals(validationState)) semantic = parseFluxColor("warning");
        else hasValidation = false;
        int focused = hasValidation ? semantic : accent;
        int resting = hasValidation ? semantic : outline;
        int[][] states = new int[][] {
            new int[] { -android.R.attr.state_enabled },
            new int[] { android.R.attr.state_focused },
            new int[] {}
        };
        view.setBackgroundTintList(new ColorStateList(states, new int[] { withAlpha(resting, 96), focused, resting }));
        view.setTextColor(parseFluxColor("text"));
        view.setHintTextColor(parseFluxColor("textMuted"));
    }

    public void setTextInputValidationMessage(EditText view, String validationState, String message) {
        if ("normal".equals(validationState) || message == null || message.isEmpty()) {
            view.setError(null);
            return;
        }
        view.setError(message, null);
    }

    public void styleCheckable(CompoundButton view) {
        applyFluxTextLocales(view);
        int accent = parseFluxColor("accent");
        int outline = parseFluxColor("outline");
        int[][] states = new int[][] {
            new int[] { -android.R.attr.state_enabled },
            new int[] { android.R.attr.state_checked },
            new int[] {}
        };
        ColorStateList controlTint = new ColorStateList(states, new int[] { withAlpha(outline, 96), accent, outline });
        if (view instanceof android.widget.Switch) {
            android.widget.Switch toggle = (android.widget.Switch)view;
            toggle.setThumbTintList(controlTint);
            toggle.setTrackTintList(new ColorStateList(states, new int[] { withAlpha(outline, 48), withAlpha(accent, 96), withAlpha(outline, 72) }));
        } else {
            view.setButtonTintList(controlTint);
        }
        view.setTextColor(parseFluxColor("text"));
    }

    public void styleText(TextView view, String color, float size, boolean bold, boolean italic, boolean underline, boolean strike) {
        applyFluxTextLocales(view);
        if (color != null) view.setTextColor(parseFluxColor(color));
        if (size > 0) view.setTextSize(size);
        int typefaceStyle = (bold ? Typeface.BOLD : 0) | (italic ? Typeface.ITALIC : 0);
        view.setTypeface(view.getTypeface(), typefaceStyle);
        int flags = view.getPaintFlags();
        flags &= ~(Paint.UNDERLINE_TEXT_FLAG | Paint.STRIKE_THRU_TEXT_FLAG);
        if (underline) flags |= Paint.UNDERLINE_TEXT_FLAG;
        if (strike) flags |= Paint.STRIKE_THRU_TEXT_FLAG;
        view.setPaintFlags(flags);
    }

    public void styleTextLayout(TextView view, String fontFamily, int letterSpacing, int lineHeightPercent, String align, String wrapMode, String ellipsize, int maxLines, int maxWidthChars) {
        if (fontFamily != null && !fontFamily.isEmpty()) {
            int style = view.getTypeface() == null ? Typeface.NORMAL : view.getTypeface().getStyle();
            view.setTypeface(Typeface.create(fontFamily, style));
        }
        if (letterSpacing != Integer.MIN_VALUE) {
            float density = getResources().getDisplayMetrics().density;
            float textSize = Math.max(view.getTextSize(), 1.0f);
            view.setLetterSpacing((letterSpacing * density) / textSize);
        }
        if (lineHeightPercent > 0) view.setLineSpacing(0.0f, lineHeightPercent / 100.0f);
        if (align != null) {
            int vertical = view.getGravity() & Gravity.VERTICAL_GRAVITY_MASK;
            int horizontal = Gravity.LEFT;
            if ("center".equals(align)) horizontal = Gravity.CENTER_HORIZONTAL;
            else if ("right".equals(align)) horizontal = Gravity.RIGHT;
            else if ("fill".equals(align)) horizontal = Gravity.FILL_HORIZONTAL;
            view.setGravity(vertical | horizontal);
        }
        if (wrapMode != null && Build.VERSION.SDK_INT >= 23) {
            if ("char".equals(wrapMode)) view.setBreakStrategy(android.text.Layout.BREAK_STRATEGY_SIMPLE);
            else view.setBreakStrategy(android.text.Layout.BREAK_STRATEGY_HIGH_QUALITY);
        }
        if (ellipsize != null) {
            if ("none".equals(ellipsize)) view.setEllipsize(null);
            else if ("start".equals(ellipsize)) view.setEllipsize(TextUtils.TruncateAt.START);
            else if ("middle".equals(ellipsize)) view.setEllipsize(TextUtils.TruncateAt.MIDDLE);
            else if ("end".equals(ellipsize)) view.setEllipsize(TextUtils.TruncateAt.END);
        }
        if (maxLines > 0) view.setMaxLines(maxLines);
        if (maxWidthChars >= 0) view.setMaxEms(maxWidthChars == 0 ? Integer.MAX_VALUE : maxWidthChars);
    }

    public void styleImageFit(ImageView view, String fit) {
        if ("fill".equals(fit)) view.setScaleType(ImageView.ScaleType.FIT_XY);
        else if ("cover".equals(fit)) view.setScaleType(ImageView.ScaleType.CENTER_CROP);
        else if ("scaleDown".equals(fit) || "scale_down".equals(fit)) view.setScaleType(ImageView.ScaleType.CENTER_INSIDE);
        else view.setScaleType(ImageView.ScaleType.FIT_CENTER);
    }

    public void configureImage(ImageView view, String source, String fit, String alt, boolean canShrink) {
        view.setAdjustViewBounds(canShrink);
        styleImageFit(view, fit);
        view.setContentDescription(alt);
        if (source == null || source.isEmpty()) {
            view.setImageDrawable(null);
            return;
        }
        if (source.startsWith("asset://")) {
            String assetName = source.substring("asset://".length());
            if (assetName.isEmpty() || assetName.startsWith("/") || assetName.equals("..") || assetName.contains("../") || assetName.endsWith("/..")) {
                view.setImageDrawable(null);
                return;
            }
            try (java.io.InputStream stream = getAssets().open(assetName)) {
                android.graphics.drawable.Drawable drawable = android.graphics.drawable.Drawable.createFromStream(stream, assetName);
                view.setImageDrawable(drawable);
            } catch (java.io.IOException error) {
                view.setImageDrawable(null);
            }
            return;
        }
        if (!source.contains("://")) {
            String assetSource = source.startsWith("assets/") ? source.substring(7) : source;
            try (java.io.InputStream input = getAssets().open(assetSource)) {
                android.graphics.drawable.Drawable drawable = android.graphics.drawable.Drawable.createFromStream(input, assetSource);
                view.setImageDrawable(drawable);
                return;
            } catch (java.io.IOException ignored) {
            }
        }
        Uri uri = source.contains("://") ? Uri.parse(source) : Uri.fromFile(new File(source));
        view.setImageURI(uri);
    }

    public void transformView(View view, float translateX, float translateY, float rotation, float scaleX, float scaleY, float originXPercent, float originYPercent) {
        view.setTranslationX(translateX);
        view.setTranslationY(translateY);
        view.setRotation(rotation);
        view.setScaleX(scaleX);
        view.setScaleY(scaleY);
        view.post(() -> {
            view.setPivotX(view.getWidth() * originXPercent / 100.0f);
            view.setPivotY(view.getHeight() * originYPercent / 100.0f);
        });
    }

    public void setTooltip(View view, String text) {
        if (Build.VERSION.SDK_INT >= 26) view.setTooltipText(text);
    }

    public void setAccessibility(View view, String label, String description) {
        if (label == null || label.isEmpty()) {
            view.setContentDescription(description);
        } else if (description == null || description.isEmpty()) {
            view.setContentDescription(label);
        } else {
            view.setContentDescription(label + ". " + description);
        }
    }

    public void setAccessibilityValue(View view, String value) {
        if (Build.VERSION.SDK_INT >= 30) view.setStateDescription(value);
    }

    private FluxAccessibilityMetadata accessibilityMetadata(View view) {
        Object existing = view.getTag();
        if (existing instanceof FluxAccessibilityMetadata) return (FluxAccessibilityMetadata) existing;
        FluxAccessibilityMetadata metadata = new FluxAccessibilityMetadata();
        view.setTag(metadata);
        return metadata;
    }

    private void installFluxAccessibilityDelegate(View view) {
        view.setAccessibilityDelegate(new View.AccessibilityDelegate() {
            @Override public void onInitializeAccessibilityNodeInfo(View host, AccessibilityNodeInfo info) {
                super.onInitializeAccessibilityNodeInfo(host, info);
                Object tag = host.getTag();
                if (!(tag instanceof FluxAccessibilityMetadata)) return;
                FluxAccessibilityMetadata metadata = (FluxAccessibilityMetadata) tag;
                String role = metadata.role;
                if (role != null) {
                    final String className;
                    if ("button".equals(role)) className = "android.widget.Button";
                    else if ("textBox".equals(role)) className = "android.widget.EditText";
                    else if ("checkbox".equals(role)) className = "android.widget.CheckBox";
                    else if ("radio".equals(role)) className = "android.widget.RadioButton";
                    else if ("image".equals(role)) className = "android.widget.ImageView";
                    else if ("switch".equals(role)) className = "android.widget.Switch";
                    else className = "android.widget.TextView";
                    info.setClassName(className);
                    if (Build.VERSION.SDK_INT >= 28) info.setHeading("heading".equals(role));
                }
                if (metadata.actionLabel != null && !metadata.actionLabel.isEmpty()) {
                    info.removeAction(AccessibilityNodeInfo.AccessibilityAction.ACTION_CLICK);
                    info.addAction(new AccessibilityNodeInfo.AccessibilityAction(
                            AccessibilityNodeInfo.ACTION_CLICK, metadata.actionLabel));
                }
                if (metadata.longPressLabel != null && !metadata.longPressLabel.isEmpty()) {
                    info.removeAction(AccessibilityNodeInfo.AccessibilityAction.ACTION_LONG_CLICK);
                    info.addAction(new AccessibilityNodeInfo.AccessibilityAction(
                            AccessibilityNodeInfo.ACTION_LONG_CLICK, metadata.longPressLabel));
                }
                if (metadata.customActionLabels != null) {
                    for (int index = 0; index < metadata.customActionLabels.length; index++) {
                        info.addAction(new AccessibilityNodeInfo.AccessibilityAction(
                                0x02000000 + index, metadata.customActionLabels[index]));
                    }
                }
            }

            @Override public boolean performAccessibilityAction(View host, int action, android.os.Bundle args) {
                Object tag = host.getTag();
                if (tag instanceof FluxAccessibilityMetadata) {
                    FluxAccessibilityMetadata metadata = (FluxAccessibilityMetadata) tag;
                    int index = action - 0x02000000;
                    if (metadata.customActionLabels != null && index >= 0 && index < metadata.customActionLabels.length) {
                        nativeOnAccessibilityAction(host.getId(), index);
                        return true;
                    }
                }
                return super.performAccessibilityAction(host, action, args);
            }
        });
    }

    public void setAccessibilityRole(View view, String role) {
        if (view == null) return;
        FluxAccessibilityMetadata metadata = accessibilityMetadata(view);
        metadata.role = role;
        if (Build.VERSION.SDK_INT >= 28) view.setAccessibilityHeading("heading".equals(role));
        installFluxAccessibilityDelegate(view);
    }

    public void setAccessibilityActionLabels(View view, String actionLabel, String longPressLabel) {
        if (view == null) return;
        FluxAccessibilityMetadata metadata = accessibilityMetadata(view);
        metadata.actionLabel = actionLabel;
        metadata.longPressLabel = longPressLabel;
        installFluxAccessibilityDelegate(view);
        view.sendAccessibilityEvent(android.view.accessibility.AccessibilityEvent.TYPE_WINDOW_CONTENT_CHANGED);
    }

    public void setAccessibilityCustomActions(View view, String[] labels) {
        if (view == null) return;
        FluxAccessibilityMetadata metadata = accessibilityMetadata(view);
        metadata.customActionLabels = labels == null ? null : labels.clone();
        installFluxAccessibilityDelegate(view);
        view.sendAccessibilityEvent(android.view.accessibility.AccessibilityEvent.TYPE_WINDOW_CONTENT_CHANGED);
    }

    public void setAccessibilityHidden(View view, boolean hidden) {
        view.setImportantForAccessibility(hidden ? View.IMPORTANT_FOR_ACCESSIBILITY_NO_HIDE_DESCENDANTS : View.IMPORTANT_FOR_ACCESSIBILITY_AUTO);
    }

    public void updateTextInputSubmit(EditText view, boolean onSubmit, boolean multiline, boolean submitOnEnter) {
        final int viewId = view.getId();
        view.setOnEditorActionListener(null);
        if (onSubmit && submitOnEnter) {
            view.setImeOptions(EditorInfo.IME_ACTION_DONE);
            view.setOnEditorActionListener((editor, actionId, event) -> {
                boolean enter = event != null
                    && event.getKeyCode() == KeyEvent.KEYCODE_ENTER
                    && event.getAction() == KeyEvent.ACTION_DOWN;
                if (actionId == EditorInfo.IME_ACTION_DONE || enter) {
                    nativeOnSubmit(viewId, editor.getText().toString());
                    return true;
                }
                return false;
            });
        } else if (multiline) {
            view.setImeOptions(EditorInfo.IME_FLAG_NO_ENTER_ACTION);
        } else {
            view.setImeOptions(EditorInfo.IME_ACTION_NONE);
        }
    }

    public void wireTextInput(EditText view, boolean onChange, boolean onSubmit, boolean multiline, boolean submitOnEnter) {
        final int viewId = view.getId();
        view.addTextChangedListener(new TextWatcher() {
            @Override public void beforeTextChanged(CharSequence s, int start, int count, int after) {}
            @Override public void onTextChanged(CharSequence s, int start, int before, int count) {
                if (restoringInput) return;
                String text = s.toString();
                textValues.put(viewId, text);
                if (onChange) nativeOnTextChanged(viewId, text);
            }
            @Override public void afterTextChanged(Editable s) {
                if (restoringInput) return;
                rememberSelection(viewId, view.getSelectionStart(), view.getSelectionEnd());
                int composingStart = BaseInputConnection.getComposingSpanStart(s);
                int composingEnd = BaseInputConnection.getComposingSpanEnd(s);
                if (composingStart >= 0 && composingEnd > composingStart) {
                    composingStarts.put(viewId, composingStart);
                    composingEnds.put(viewId, composingEnd);
                } else {
                    composingStarts.remove(viewId);
                    composingEnds.remove(viewId);
                }
            }
        });
        updateTextInputSubmit(view, onSubmit, multiline, submitOnEnter);
    }
}
"#;
    let picker_enabled =
        c_source.contains("Java_app_flux_runtime_FluxActivity_nativeOnPickerResult");
    let camera_enabled =
        c_source.contains("Java_app_flux_runtime_FluxActivity_nativeOnCameraResult");
    let mut picker_declarations = String::new();
    if picker_enabled {
        picker_declarations.push_str(
            r#"
    private static final int FLUX_PICK_FILE = 7001;
    private static final int FLUX_PICK_MEDIA = 7002;
    private static final int FLUX_PICK_DIRECTORY = 7003;
    private native void nativeOnPickerResult(int kind, String uri);"#,
        );
    }
    if camera_enabled {
        picker_declarations.push_str(
            r#"
    private static final int FLUX_CAPTURE_IMAGE = 7004;
    private native void nativeOnCameraResult(String uri);
    private Uri fluxPendingCameraUri;"#,
        );
    }
    let mut picker_methods = String::new();
    if picker_enabled {
        picker_methods.push_str(
            r#"

    private void fluxLaunchDocumentPicker(int requestCode, String[] mimeTypes) {
        Intent intent = new Intent(Intent.ACTION_OPEN_DOCUMENT);
        intent.addCategory(Intent.CATEGORY_OPENABLE);
        intent.setType("*/*");
        if (mimeTypes != null) intent.putExtra(Intent.EXTRA_MIME_TYPES, mimeTypes);
        intent.addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION | Intent.FLAG_GRANT_PERSISTABLE_URI_PERMISSION);
        try {
            startActivityForResult(intent, requestCode);
        } catch (RuntimeException failure) {
            nativeOnPickerResult(requestCode - 7000, null);
        }
    }

    public void fluxPickFile() {
        fluxLaunchDocumentPicker(FLUX_PICK_FILE, null);
    }

    public void fluxPickMedia() {
        fluxLaunchDocumentPicker(FLUX_PICK_MEDIA, new String[] { "image/*", "video/*", "audio/*" });
    }

    public void fluxPickDirectory() {
        Intent intent = new Intent(Intent.ACTION_OPEN_DOCUMENT_TREE);
        intent.addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION | Intent.FLAG_GRANT_WRITE_URI_PERMISSION | Intent.FLAG_GRANT_PERSISTABLE_URI_PERMISSION);
        try {
            startActivityForResult(intent, FLUX_PICK_DIRECTORY);
        } catch (RuntimeException failure) {
            nativeOnPickerResult(3, null);
        }
    }"#,
        );
    }
    if camera_enabled {
        picker_methods.push_str(
            r#"

    public boolean fluxCaptureImage() {
        if (fluxPendingCameraUri != null) return false;
        android.content.ContentValues values = new android.content.ContentValues();
        values.put(android.provider.MediaStore.Images.Media.DISPLAY_NAME, "flux-" + System.currentTimeMillis() + ".jpg");
        values.put(android.provider.MediaStore.Images.Media.MIME_TYPE, "image/jpeg");
        Uri outputUri = getContentResolver().insert(android.provider.MediaStore.Images.Media.EXTERNAL_CONTENT_URI, values);
        if (outputUri == null) return false;
        Intent intent = new Intent(android.provider.MediaStore.ACTION_IMAGE_CAPTURE);
        intent.putExtra(android.provider.MediaStore.EXTRA_OUTPUT, outputUri);
        intent.addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION | Intent.FLAG_GRANT_WRITE_URI_PERMISSION);
        fluxPendingCameraUri = outputUri;
        try {
            startActivityForResult(intent, FLUX_CAPTURE_IMAGE);
            return true;
        } catch (RuntimeException failure) {
            fluxPendingCameraUri = null;
            try {
                getContentResolver().delete(outputUri, null, null);
            } catch (RuntimeException ignored) {
            }
            return false;
        }
    }"#,
        );
    }
    if picker_enabled || camera_enabled {
        picker_methods.push_str("\n\n    @Override\n    protected void onActivityResult(int requestCode, int resultCode, Intent data) {\n");
        if camera_enabled {
            picker_methods.push_str(
                r#"        if (requestCode == FLUX_CAPTURE_IMAGE) {
            Uri capturedUri = fluxPendingCameraUri;
            fluxPendingCameraUri = null;
            String selectedUri = null;
            if (resultCode == RESULT_OK && capturedUri != null) {
                selectedUri = capturedUri.toString();
            } else if (capturedUri != null) {
                try {
                    getContentResolver().delete(capturedUri, null, null);
                } catch (RuntimeException ignored) {
                }
            }
            nativeOnCameraResult(selectedUri);
            return;
        }
"#,
            );
        }
        if picker_enabled {
            picker_methods.push_str(
                r#"        if (requestCode == FLUX_PICK_FILE || requestCode == FLUX_PICK_MEDIA || requestCode == FLUX_PICK_DIRECTORY) {
            String selectedUri = null;
            if (resultCode == RESULT_OK && data != null && data.getData() != null) {
                Uri uri = data.getData();
                selectedUri = uri.toString();
                int flags = data.getFlags() & (Intent.FLAG_GRANT_READ_URI_PERMISSION | Intent.FLAG_GRANT_WRITE_URI_PERMISSION);
                try {
                    getContentResolver().takePersistableUriPermission(uri, flags);
                } catch (SecurityException ignored) {
                }
            }
            nativeOnPickerResult(requestCode - 7000, selectedUri);
            return;
        }
"#,
            );
        }
        picker_methods
            .push_str("        super.onActivityResult(requestCode, resultCode, data);\n    }");
    }
    let dialog_confirm_enabled =
        c_source.contains("Java_app_flux_runtime_FluxActivity_nativeOnDialogConfirm");
    let dialog_choose_enabled =
        c_source.contains("Java_app_flux_runtime_FluxActivity_nativeOnDialogChoose");
    let mut dialog_declarations = String::new();
    let mut dialog_methods = String::new();
    if dialog_confirm_enabled {
        dialog_declarations
            .push_str("    private static native void nativeOnDialogConfirm(long callback);");
        dialog_methods.push_str(
            r#"

    public void fluxShowConfirmDialog(String title, String message, String cancelLabel, String confirmLabel, long callback) {
        new android.app.AlertDialog.Builder(this)
                .setTitle(title)
                .setMessage(message)
                .setNegativeButton(cancelLabel, null)
                .setPositiveButton(confirmLabel, (dialog, which) -> nativeOnDialogConfirm(callback))
                .show();
    }"#,
        );
    }
    if dialog_choose_enabled {
        if !dialog_declarations.is_empty() {
            dialog_declarations.push('\n');
        }
        dialog_declarations.push_str(
            "    private static native void nativeOnDialogChoose(long callback, long index);",
        );
        dialog_methods.push_str(
            r#"

    public void fluxShowChooseDialog(String title, String message, String[] options, String cancelLabel, long callback) {
        new android.app.AlertDialog.Builder(this)
                .setTitle(title)
                .setMessage(message)
                .setItems(options, (dialog, which) -> nativeOnDialogChoose(callback, which))
                .setNegativeButton(cancelLabel, null)
                .show();
    }"#,
        );
    }
    let frame_enabled = c_source.contains("Java_app_flux_runtime_FluxActivity_nativeOnFrame");
    let timeline_enabled =
        c_source.contains("Java_app_flux_runtime_FluxActivity_nativeOnTimelineFrame");
    let mut frame_declarations = String::new();
    let mut frame_methods = String::new();
    if frame_enabled {
        frame_declarations.push_str("    private static native void nativeOnFrame(long callback);");
        frame_methods.push_str(
            r#"

    public void fluxRequestFrame(long callback) {
        View root = getWindow() == null ? null : getWindow().getDecorView();
        if (root != null) root.postOnAnimation(() -> nativeOnFrame(callback));
    }"#,
        );
    }
    if timeline_enabled {
        if !frame_declarations.is_empty() {
            frame_declarations.push('\n');
        }
        frame_declarations.push_str(
            "    private static native void nativeOnTimelineFrame(long callback, long progress);",
        );
        frame_methods.push_str(
            r#"

    public void fluxStartTimeline(long durationMs, long callback) {
        View root = getWindow() == null ? null : getWindow().getDecorView();
        if (root == null) return;
        final long safeDurationMs = Math.max(0L, durationMs);
        final long durationNanos = safeDurationMs > Long.MAX_VALUE / 1000000L
                ? Long.MAX_VALUE
                : safeDurationMs * 1000000L;
        root.postOnAnimation(new Runnable() {
            private long startNanos = -1L;

            @Override public void run() {
                long now = System.nanoTime();
                if (startNanos < 0L) startNanos = now;
                long elapsed = Math.max(0L, now - startNanos);
                long progress = durationNanos == 0L || elapsed >= durationNanos
                        ? 1000L
                        : Math.min(1000L, (long)(((double) elapsed * 1000.0) / (double) durationNanos));
                nativeOnTimelineFrame(callback, progress);
                if (progress < 1000L) root.postOnAnimation(this);
            }
        });
    }"#,
        );
    }
    source
        .replace("__FLUX_DIALOG_DECLARATIONS__", dialog_declarations.as_str())
        .replace("__FLUX_DIALOG_METHODS__", dialog_methods.as_str())
        .replace("__FLUX_FRAME_DECLARATIONS__", frame_declarations.as_str())
        .replace("__FLUX_FRAME_METHODS__", frame_methods.as_str())
        .replace("__FLUX_PICKER_DECLARATIONS__", picker_declarations.as_str())
        .replace("__FLUX_PICKER_METHODS__", picker_methods.as_str())
}

const ANDROID_WORK_MANAGER_VERSION: &str = "2.11.2";

#[derive(Debug, Clone, PartialEq, Eq)]
struct MavenArtifact {
    group: String,
    name: String,
    version: String,
    packaging: String,
}

fn android_work_manager_classpath() -> Result<Vec<PathBuf>, CliError> {
    if let Some(value) = env::var_os("FLUX_ANDROID_WORKMANAGER_CLASSPATH") {
        let paths = env::split_paths(&value).collect::<Vec<_>>();
        if paths.is_empty() {
            return Err(CliError::Message(
                "FLUX_ANDROID_WORKMANAGER_CLASSPATH must contain at least one jar".to_string(),
            ));
        }
        if let Some(path) = paths.iter().find(|path| !path.is_file()) {
            return Err(CliError::Message(format!(
                "FLUX_ANDROID_WORKMANAGER_CLASSPATH entry '{}' is not a file",
                path.display()
            )));
        }
        return Ok(paths);
    }
    provision_android_work_manager_classpath()
}

fn provision_android_work_manager_classpath() -> Result<Vec<PathBuf>, CliError> {
    let cache_root =
        android_dependency_cache_dir().join(format!("workmanager-{ANDROID_WORK_MANAGER_VERSION}"));
    fs::create_dir_all(&cache_root)
        .map_err(|error| format!("failed to create Android dependency cache: {error}"))?;
    let artifacts = resolve_maven_runtime_graph(
        "androidx.work",
        "work-runtime",
        ANDROID_WORK_MANAGER_VERSION,
        &cache_root,
    )?;
    let mut classpath = Vec::new();
    for artifact in artifacts {
        if artifact.packaging == "pom" {
            continue;
        }
        let extension = if artifact.packaging == "aar" {
            "aar"
        } else {
            "jar"
        };
        let downloaded = cache_root.join(format!(
            "{}-{}-{}.{}",
            artifact.group.replace('.', "_"),
            artifact.name,
            artifact.version,
            extension
        ));
        download_maven_artifact(&artifact, extension, &downloaded)?;
        if extension == "aar" {
            let classes = downloaded.with_extension("classes.jar");
            if !classes.is_file() {
                let output = Command::new("unzip")
                    .args(["-p"])
                    .arg(&downloaded)
                    .arg("classes.jar")
                    .output()
                    .map_err(|error| {
                        format!(
                            "failed to launch unzip for Android dependency '{}': {error}",
                            downloaded.display()
                        )
                    })?;
                if !output.status.success() || output.stdout.is_empty() {
                    continue;
                }
                fs::write(&classes, output.stdout).map_err(|error| {
                    format!(
                        "failed to cache Android dependency classes '{}': {error}",
                        classes.display()
                    )
                })?;
            }
            classpath.push(classes);
        } else {
            classpath.push(downloaded);
        }
    }
    classpath.sort();
    classpath.dedup();
    Ok(classpath)
}

fn android_dependency_cache_dir() -> PathBuf {
    if let Some(path) = env::var_os("FLUX_CACHE_DIR") {
        return PathBuf::from(path).join("android/dependencies");
    }
    if let Some(path) = env::var_os("XDG_CACHE_HOME") {
        return PathBuf::from(path).join("flux/android/dependencies");
    }
    if let Some(home) = env::var_os("HOME") {
        return PathBuf::from(home).join(".cache/flux/android/dependencies");
    }
    env::temp_dir().join("flux-cache/android/dependencies")
}

fn resolve_maven_runtime_graph(
    root_group: &str,
    root_name: &str,
    root_version: &str,
    cache_root: &Path,
) -> Result<Vec<MavenArtifact>, CliError> {
    let mut selected = HashMap::<(String, String), MavenArtifact>::new();
    let mut queue = vec![(
        root_group.to_string(),
        root_name.to_string(),
        root_version.to_string(),
    )];
    let mut processed = HashSet::<(String, String, String)>::new();
    while let Some((group, name, version)) = queue.pop() {
        if !processed.insert((group.clone(), name.clone(), version.clone())) {
            continue;
        }
        let pom_path = cache_root.join(format!(
            "{}-{}-{}.pom",
            group.replace('.', "_"),
            name,
            version
        ));
        download_maven_file(&group, &name, &version, "pom", &pom_path)?;
        let pom = fs::read_to_string(&pom_path).map_err(|error| {
            format!(
                "failed to read cached Maven metadata '{}': {error}",
                pom_path.display()
            )
        })?;
        let packaging = xml_tag_value(&pom, "packaging").unwrap_or_else(|| "jar".to_string());
        let candidate = MavenArtifact {
            group: group.clone(),
            name: name.clone(),
            version: version.clone(),
            packaging,
        };
        let key = (group.clone(), name.clone());
        let replace = selected
            .get(&key)
            .is_none_or(|existing| maven_version_is_newer(&version, &existing.version));
        if replace {
            selected.insert(key, candidate);
        }
        for (dep_group, dep_name, dep_version) in parse_maven_dependencies(&pom)? {
            let dep_key = (dep_group.clone(), dep_name.clone());
            let should_queue = selected
                .get(&dep_key)
                .is_none_or(|existing| maven_version_is_newer(&dep_version, &existing.version));
            if should_queue {
                queue.push((dep_group, dep_name, dep_version));
            }
        }
    }
    let mut artifacts = selected.into_values().collect::<Vec<_>>();
    artifacts.sort_by(|left, right| {
        (&left.group, &left.name, &left.version).cmp(&(&right.group, &right.name, &right.version))
    });
    Ok(artifacts)
}

fn parse_maven_dependencies(pom: &str) -> Result<Vec<(String, String, String)>, CliError> {
    let properties = xml_section(pom, "properties").unwrap_or_default();
    let project_version = xml_tag_value(pom, "version").unwrap_or_default();
    let dependency_management = xml_section(pom, "dependencyManagement").unwrap_or_default();
    let mut managed = HashMap::<(String, String), String>::new();
    for block in xml_sections(&dependency_management, "dependency") {
        let Some(group) = xml_tag_value(&block, "groupId") else {
            continue;
        };
        let Some(name) = xml_tag_value(&block, "artifactId") else {
            continue;
        };
        let Some(version) = xml_tag_value(&block, "version") else {
            continue;
        };
        let version = resolve_maven_value(&version, &properties, &project_version);
        if !version.contains("${") {
            managed.insert((group, name), normalize_maven_version(&version));
        }
    }
    let ordinary = if dependency_management.is_empty() {
        pom.to_string()
    } else {
        pom.replacen(
            &format!("<dependencyManagement>{dependency_management}</dependencyManagement>"),
            "",
            1,
        )
    };
    let mut dependencies = Vec::new();
    for block in xml_sections(&ordinary, "dependency") {
        let scope = xml_tag_value(&block, "scope").unwrap_or_else(|| "compile".to_string());
        let optional = xml_tag_value(&block, "optional").unwrap_or_default();
        if matches!(scope.as_str(), "test" | "provided" | "system") || optional == "true" {
            continue;
        }
        let Some(group) = xml_tag_value(&block, "groupId") else {
            continue;
        };
        let Some(name) = xml_tag_value(&block, "artifactId") else {
            continue;
        };
        let version = xml_tag_value(&block, "version")
            .map(|value| resolve_maven_value(&value, &properties, &project_version))
            .or_else(|| managed.get(&(group.clone(), name.clone())).cloned())
            .ok_or_else(|| {
                CliError::Message(format!(
                    "Maven metadata for {group}:{name} does not declare a dependency version"
                ))
            })?;
        if version.contains("${") {
            return Err(CliError::Message(format!(
                "Maven metadata for {group}:{name} contains unresolved version '{version}'"
            )));
        }
        dependencies.push((group, name, normalize_maven_version(&version)));
    }
    Ok(dependencies)
}

fn xml_section(text: &str, tag: &str) -> Option<String> {
    let start_tag = format!("<{tag}>");
    let end_tag = format!("</{tag}>");
    let start = text.find(&start_tag)? + start_tag.len();
    let end = text[start..].find(&end_tag)? + start;
    Some(text[start..end].to_string())
}

fn xml_sections(text: &str, tag: &str) -> Vec<String> {
    let mut remaining = text;
    let mut sections = Vec::new();
    let start_tag = format!("<{tag}>");
    let end_tag = format!("</{tag}>");
    while let Some(start_offset) = remaining.find(&start_tag) {
        let content_start = start_offset + start_tag.len();
        let Some(end_offset) = remaining[content_start..].find(&end_tag) else {
            break;
        };
        let end = content_start + end_offset;
        sections.push(remaining[content_start..end].to_string());
        remaining = &remaining[end + end_tag.len()..];
    }
    sections
}

fn xml_tag_value(text: &str, tag: &str) -> Option<String> {
    xml_section(text, tag).map(|value| value.trim().to_string())
}

fn resolve_maven_value(value: &str, properties: &str, project_version: &str) -> String {
    let mut resolved = value.to_string();
    for _ in 0..8 {
        let Some(start) = resolved.find("${") else {
            break;
        };
        let Some(relative_end) = resolved[start + 2..].find('}') else {
            break;
        };
        let end = start + 2 + relative_end;
        let key = &resolved[start + 2..end];
        let replacement = match key {
            "project.version" | "pom.version" => Some(project_version.to_string()),
            _ => xml_tag_value(properties, key),
        };
        let Some(replacement) = replacement else {
            break;
        };
        resolved.replace_range(start..=end, &replacement);
    }
    resolved
}

fn normalize_maven_version(version: &str) -> String {
    let version = version.trim();
    if version.starts_with('[') && version.ends_with(']') && !version.contains(',') {
        return version[1..version.len() - 1].to_string();
    }
    if matches!(version.as_bytes().first(), Some(b'[' | b'('))
        && let Some(comma) = version.find(',')
    {
        return version[1..comma].trim().to_string();
    }
    version.to_string()
}

fn maven_version_is_newer(candidate: &str, existing: &str) -> bool {
    let key = |value: &str| {
        value
            .split(|character: char| !character.is_ascii_digit())
            .filter(|part| !part.is_empty())
            .map(|part| part.parse::<u64>().unwrap_or(0))
            .collect::<Vec<_>>()
    };
    let candidate_key = key(candidate);
    let existing_key = key(existing);
    candidate_key > existing_key || (candidate_key == existing_key && candidate > existing)
}

fn download_maven_artifact(
    artifact: &MavenArtifact,
    extension: &str,
    destination: &Path,
) -> Result<(), CliError> {
    download_maven_file(
        &artifact.group,
        &artifact.name,
        &artifact.version,
        extension,
        destination,
    )
}

fn download_maven_file(
    group: &str,
    name: &str,
    version: &str,
    extension: &str,
    destination: &Path,
) -> Result<(), CliError> {
    if destination.is_file() {
        return Ok(());
    }
    let relative = format!(
        "{}/{}/{}/{}-{}.{}",
        group.replace('.', "/"),
        name,
        version,
        name,
        version,
        extension
    );
    let temporary = destination.with_extension(format!("{extension}.part"));
    let repositories = [
        "https://dl.google.com/dl/android/maven2",
        "https://repo.maven.apache.org/maven2",
    ];
    let mut last_error = String::new();
    for repository in repositories {
        let url = format!("{repository}/{relative}");
        let output = Command::new("curl")
            .args(["-fL", "--retry", "2", "--connect-timeout", "10", "-o"])
            .arg(&temporary)
            .arg(&url)
            .output()
            .map_err(|error| format!("failed to launch curl for Android dependency: {error}"))?;
        if output.status.success() && temporary.is_file() {
            fs::rename(&temporary, destination).map_err(|error| {
                format!(
                    "failed to finalize Android dependency '{}': {error}",
                    destination.display()
                )
            })?;
            return Ok(());
        }
        last_error = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let _ = fs::remove_file(&temporary);
    }
    Err(CliError::Message(format!(
        "failed to acquire Android dependency {group}:{name}:{version} ({extension}): {last_error}"
    )))
}

fn compile_android_activity_dex(
    c_source: &str,
    manifest: &fluxc::project::PackageManifest,
    toolchain: &AndroidToolchain,
    staging: &Path,
    dex_output: &Path,
) -> Result<(), CliError> {
    if !android_has_generated_java(c_source) {
        return Ok(());
    }
    let d8 = toolchain.build_tools.join("d8");
    if !d8.is_file() {
        return Err(CliError::Message(format!(
            "Android build-tools '{}' do not include d8, which is required for compiler-generated native UI glue",
            toolchain.build_tools.display()
        )));
    }
    let java_dir = staging.join("java/app/flux/runtime");
    let classes_dir = staging.join("java-classes");
    fs::create_dir_all(&java_dir)
        .map_err(|error| format!("failed to create generated Android Java directory: {error}"))?;
    fs::create_dir_all(&classes_dir)
        .map_err(|error| format!("failed to create generated Android class directory: {error}"))?;
    fs::create_dir_all(dex_output)
        .map_err(|error| format!("failed to create generated Android dex directory: {error}"))?;
    let mut java_sources = Vec::new();
    if android_has_generated_activity(c_source) {
        let java_source = java_dir.join("FluxActivity.java");
        fs::write(&java_source, android_activity_java_source(c_source)).map_err(|error| {
            format!("failed to write compiler-generated Android activity: {error}")
        })?;
        java_sources.push(java_source);
    }
    if android_has_generated_background_runner(c_source) {
        let runner_source = java_dir.join("FluxBackgroundRunner.java");
        fs::write(&runner_source, android_background_runner_java_source()).map_err(|error| {
            format!("failed to write compiler-generated Android background runner: {error}")
        })?;
        java_sources.push(runner_source);
    }
    if android_has_generated_job_service(c_source) {
        let java_source = java_dir.join("FluxJobService.java");
        fs::write(&java_source, android_job_service_java_source()).map_err(|error| {
            format!("failed to write compiler-generated Android job service: {error}")
        })?;
        java_sources.push(java_source);
    }
    if android_has_generated_work_manager_worker(c_source) {
        let java_source = java_dir.join("FluxWorkManagerWorker.java");
        fs::write(&java_source, android_work_manager_worker_java_source()).map_err(|error| {
            format!("failed to write compiler-generated Android WorkManager worker: {error}")
        })?;
        java_sources.push(java_source);
    }
    if android_has_generated_secure_storage(c_source) {
        let java_source = java_dir.join("FluxSecureStorage.java");
        fs::write(&java_source, android_secure_storage_java_source()).map_err(|error| {
            format!("failed to write compiler-generated Android secure storage: {error}")
        })?;
        java_sources.push(java_source);
    }
    if android_has_generated_preferences(c_source) {
        let java_source = java_dir.join("FluxPreferences.java");
        fs::write(&java_source, android_preferences_java_source()).map_err(|error| {
            format!("failed to write compiler-generated Android preferences: {error}")
        })?;
        java_sources.push(java_source);
    }
    let work_manager_classpath = if android_has_generated_work_manager_worker(c_source) {
        android_work_manager_classpath()?
    } else {
        Vec::new()
    };
    let mut javac_classpath = vec![toolchain.android_jar.clone()];
    javac_classpath.extend(work_manager_classpath.iter().cloned());
    let javac_classpath = env::join_paths(&javac_classpath)
        .map_err(|error| format!("failed to construct Android javac classpath: {error}"))?;
    let mut javac = Command::new("javac");
    javac
        .args(["-source", "8", "-target", "8", "-classpath"])
        .arg(&javac_classpath)
        .arg("-d")
        .arg(&classes_dir)
        .args(&java_sources);
    run_checked(&mut javac, "javac compiler-generated Android runtime glue")?;
    let runtime_classes = classes_dir.join("app/flux/runtime");
    let mut generated_classes = fs::read_dir(&runtime_classes)
        .map_err(|error| {
            format!(
                "failed to read compiler-generated Android classes '{}': {error}",
                runtime_classes.display()
            )
        })?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "class")
        })
        .collect::<Vec<_>>();
    generated_classes.sort();
    if android_has_generated_activity(c_source) {
        let activity_class = runtime_classes.join("FluxActivity.class");
        if !generated_classes.iter().any(|path| path == &activity_class) {
            return Err(CliError::Message(format!(
                "javac did not produce the compiler-generated Android activity class '{}'",
                activity_class.display()
            )));
        }
    }
    if android_has_generated_background_runner(c_source) {
        let class_path = runtime_classes.join("FluxBackgroundRunner.class");
        if !generated_classes.iter().any(|path| path == &class_path) {
            return Err(CliError::Message(format!(
                "javac did not produce compiler-generated Android background class '{}'",
                class_path.display()
            )));
        }
    }
    if android_has_generated_job_service(c_source) {
        let class_path = runtime_classes.join("FluxJobService.class");
        if !generated_classes.iter().any(|path| path == &class_path) {
            return Err(CliError::Message(format!(
                "javac did not produce compiler-generated Android job service class '{}'",
                class_path.display()
            )));
        }
    }
    if android_has_generated_work_manager_worker(c_source) {
        let class_path = runtime_classes.join("FluxWorkManagerWorker.class");
        if !generated_classes.iter().any(|path| path == &class_path) {
            return Err(CliError::Message(format!(
                "javac did not produce compiler-generated Android WorkManager worker class '{}'",
                class_path.display()
            )));
        }
    }
    if android_has_generated_secure_storage(c_source) {
        let storage_class = runtime_classes.join("FluxSecureStorage.class");
        if !generated_classes.iter().any(|path| path == &storage_class) {
            return Err(CliError::Message(format!(
                "javac did not produce the compiler-generated Android secure storage class '{}'",
                storage_class.display()
            )));
        }
    }
    if android_has_generated_preferences(c_source) {
        let preferences_class = runtime_classes.join("FluxPreferences.class");
        if !generated_classes
            .iter()
            .any(|path| path == &preferences_class)
        {
            return Err(CliError::Message(format!(
                "javac did not produce the compiler-generated Android preferences class '{}'",
                preferences_class.display()
            )));
        }
    }
    let mut d8_command = Command::new(&d8);
    d8_command
        .arg("--min-api")
        .arg(manifest.android.min_sdk.to_string())
        .arg("--output")
        .arg(dex_output);
    d8_command.args(&generated_classes);
    d8_command.args(&work_manager_classpath);
    run_checked(&mut d8_command, "d8 compiler-generated Android activity")?;
    Ok(())
}

fn ensure_parent_directory(output: &Path) -> Result<(), CliError> {
    if let Some(parent) = output.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|error| format!("failed to create Android output directory: {error}"))?;
    }
    Ok(())
}

fn stage_android_package_assets(
    manifest: &fluxc::project::PackageManifest,
    staging_root: &Path,
) -> Result<bool, CliError> {
    let package_root = manifest
        .path
        .parent()
        .ok_or_else(|| "Android package manifest has no parent directory".to_string())?;
    let source_root = manifest
        .assets
        .clone()
        .unwrap_or_else(|| package_root.join("assets"));
    if !source_root.is_dir() {
        return Ok(false);
    }
    let destination_root = staging_root.join("assets");
    copy_android_asset_directory(&source_root, &destination_root)?;
    Ok(true)
}

fn copy_android_asset_directory(source: &Path, destination: &Path) -> Result<(), CliError> {
    fs::create_dir_all(destination)
        .map_err(|error| format!("failed to create Android asset directory: {error}"))?;
    for entry in fs::read_dir(source)
        .map_err(|error| format!("failed to read Android asset directory: {error}"))?
    {
        let entry =
            entry.map_err(|error| format!("failed to read Android asset entry: {error}"))?;
        let file_type = entry
            .file_type()
            .map_err(|error| format!("failed to inspect Android asset entry: {error}"))?;
        let destination_path = destination.join(entry.file_name());
        if file_type.is_symlink() {
            return Err(CliError::Message(format!(
                "package assets may not contain symbolic links: '{}'",
                entry.path().display()
            )));
        }
        if file_type.is_dir() {
            copy_android_asset_directory(&entry.path(), &destination_path)?;
        } else if file_type.is_file() {
            fs::copy(entry.path(), &destination_path)
                .map_err(|error| format!("failed to stage Android asset: {error}"))?;
        } else {
            return Err(CliError::Message(format!(
                "package assets must be regular files or directories: '{}'",
                entry.path().display()
            )));
        }
    }
    Ok(())
}

fn copy_asset_directory(source: &Path, destination: &Path) -> Result<(), CliError> {
    fs::create_dir_all(destination).map_err(|error| {
        format!(
            "failed to create asset directory '{}': {error}",
            destination.display()
        )
    })?;
    let entries = fs::read_dir(source).map_err(|error| {
        format!(
            "failed to read asset directory '{}': {error}",
            source.display()
        )
    })?;
    for entry in entries {
        let entry = entry.map_err(|error| {
            format!(
                "failed to enumerate asset directory '{}': {error}",
                source.display()
            )
        })?;
        let file_type = entry.file_type().map_err(|error| {
            format!(
                "failed to inspect package asset '{}': {error}",
                entry.path().display()
            )
        })?;
        if file_type.is_symlink() {
            return Err(CliError::Message(format!(
                "package assets may not contain symbolic links: '{}'",
                entry.path().display()
            )));
        }
        let target = destination.join(entry.file_name());
        if file_type.is_dir() {
            copy_asset_directory(&entry.path(), &target)?;
        } else if file_type.is_file() {
            fs::copy(entry.path(), &target).map_err(|error| {
                format!(
                    "failed to copy package asset '{}': {error}",
                    entry.path().display()
                )
            })?;
        } else {
            return Err(CliError::Message(format!(
                "package assets must be regular files or directories: '{}'",
                entry.path().display()
            )));
        }
    }
    Ok(())
}

fn stage_package_assets(
    manifest: &fluxc::project::PackageManifest,
    payload_root: &Path,
) -> Result<bool, CliError> {
    let Some(source) = manifest.assets.as_deref() else {
        return Ok(false);
    };
    copy_asset_directory(source, &payload_root.join("assets"))?;
    Ok(true)
}

fn build_android_aab(
    c_source: &str,
    manifest: &fluxc::project::PackageManifest,
    output: &Path,
    mode: BuildMode,
) -> Result<(), CliError> {
    let toolchain = android_toolchain(manifest)?;
    let bundletool = find_android_bundletool()?;
    let staging = android_staging_dir();
    let base = staging.join("base");
    fs::create_dir_all(base.join("manifest")).map_err(|error| {
        format!("failed to create Android App Bundle staging directory: {error}")
    })?;
    stage_android_package_assets(manifest, &base)?;

    for abi in [
        AndroidAbi::Arm64V8a,
        AndroidAbi::X86_64,
        AndroidAbi::ArmeabiV7a,
    ] {
        compile_android_native_library(c_source, manifest, mode, abi, &toolchain.ndk, &base)?;
        let _ = fs::remove_file(base.join(format!("app-{}.c", abi.name())));
    }
    compile_android_activity_dex(c_source, manifest, &toolchain, &staging, &base.join("dex"))?;

    let manifest_path = staging.join("AndroidManifest.xml");
    fs::write(
        &manifest_path,
        android_manifest_xml(manifest, mode, c_source),
    )
    .map_err(|error| format!("failed to write Android manifest: {error}"))?;
    let proto_apk = staging.join("manifest-proto.apk");
    run_checked(
        Command::new(toolchain.build_tools.join("aapt2"))
            .arg("link")
            .arg("--proto-format")
            .arg("-o")
            .arg(&proto_apk)
            .arg("-I")
            .arg(&toolchain.android_jar)
            .arg("--manifest")
            .arg(&manifest_path)
            .arg("--min-sdk-version")
            .arg(manifest.android.min_sdk.to_string())
            .arg("--target-sdk-version")
            .arg(manifest.android.target_sdk.to_string()),
        "aapt2 App Bundle manifest link",
    )?;

    let proto_contents = staging.join("proto-contents");
    run_checked(
        Command::new("unzip")
            .args(["-q"])
            .arg(&proto_apk)
            .arg("-d")
            .arg(&proto_contents),
        "unzip App Bundle manifest",
    )?;
    fs::copy(
        proto_contents.join("AndroidManifest.xml"),
        base.join("manifest/AndroidManifest.xml"),
    )
    .map_err(|error| format!("failed to stage protobuf Android manifest: {error}"))?;
    let resources = proto_contents.join("resources.pb");
    if resources.is_file() {
        fs::copy(&resources, base.join("resources.pb"))
            .map_err(|error| format!("failed to stage Android resource table: {error}"))?;
    }

    let base_zip = staging.join("base.zip");
    run_checked(
        Command::new("zip")
            .current_dir(&base)
            .args(["-q", "-r"])
            .arg(&base_zip)
            .arg("."),
        "zip Android App Bundle base module",
    )?;
    let unsigned = staging.join("unsigned.aab");
    run_checked(
        Command::new("java")
            .arg("-jar")
            .arg(&bundletool)
            .arg("build-bundle")
            .arg(format!("--modules={}", base_zip.display()))
            .arg(format!("--output={}", unsigned.display()))
            .arg("--overwrite"),
        "bundletool build-bundle",
    )?;

    ensure_parent_directory(output)?;
    fs::copy(&unsigned, output)
        .map_err(|error| format!("failed to write Android App Bundle: {error}"))?;
    let signing = android_signing_config(manifest, mode)?;
    let mut signer = Command::new("jarsigner");
    if signing.release {
        signer
            .arg("-storepass:env")
            .arg("FLUX_ANDROID_KEYSTORE_PASSWORD")
            .arg("-keypass:env")
            .arg("FLUX_ANDROID_KEY_PASSWORD")
            .env("FLUX_ANDROID_KEYSTORE_PASSWORD", &signing.store_password)
            .env("FLUX_ANDROID_KEY_PASSWORD", &signing.key_password);
    } else {
        signer.args(["-storepass", "android", "-keypass", "android"]);
    }
    signer
        .arg("-keystore")
        .arg(&signing.keystore)
        .arg(output)
        .arg(&signing.key_alias);
    run_checked(&mut signer, "jarsigner")?;
    run_checked(
        Command::new("jarsigner").arg("-verify").arg(output),
        "jarsigner verify",
    )?;
    let _ = fs::remove_dir_all(&staging);
    Ok(())
}

fn build_android_apk(
    c_source: &str,
    manifest: &fluxc::project::PackageManifest,
    output: &Path,
    mode: BuildMode,
    abi: AndroidAbi,
) -> Result<(), CliError> {
    let toolchain = android_toolchain(manifest)?;
    let staging = android_staging_dir();
    compile_android_native_library(c_source, manifest, mode, abi, &toolchain.ndk, &staging)?;
    let dex_dir = staging.join("dex");
    compile_android_activity_dex(c_source, manifest, &toolchain, &staging, &dex_dir)?;
    if android_has_generated_java(c_source) {
        fs::copy(dex_dir.join("classes.dex"), staging.join("classes.dex"))
            .map_err(|error| format!("failed to stage compiler-generated Android dex: {error}"))?;
    }

    let manifest_xml = android_manifest_xml(manifest, mode, c_source);
    let manifest_path = staging.join("AndroidManifest.xml");
    fs::write(&manifest_path, manifest_xml)
        .map_err(|error| format!("failed to write Android manifest: {error}"))?;
    let has_assets = stage_android_package_assets(manifest, &staging)?;
    let unsigned = staging.join("unsigned.apk");
    let aapt2 = toolchain.build_tools.join("aapt2");
    run_checked(
        Command::new(&aapt2)
            .arg("link")
            .arg("-o")
            .arg(&unsigned)
            .arg("-I")
            .arg(&toolchain.android_jar)
            .arg("--manifest")
            .arg(&manifest_path)
            .arg("--min-sdk-version")
            .arg(manifest.android.min_sdk.to_string())
            .arg("--target-sdk-version")
            .arg(manifest.android.target_sdk.to_string()),
        "aapt2 link",
    )?;
    let mut zip = Command::new("zip");
    zip.current_dir(&staging)
        .args(["-q", "-r"])
        .arg(&unsigned)
        .arg("lib");
    if android_has_generated_java(c_source) {
        zip.arg("classes.dex");
    }
    if has_assets {
        zip.arg("assets");
    }
    run_checked(&mut zip, "zip Android application payload")?;
    let aligned = staging.join("aligned.apk");
    run_checked(
        Command::new(toolchain.build_tools.join("zipalign"))
            .args(["-f", "4"])
            .arg(&unsigned)
            .arg(&aligned),
        "zipalign",
    )?;
    let signing = android_signing_config(manifest, mode)?;
    ensure_parent_directory(output)?;
    let mut signer = Command::new(toolchain.build_tools.join("apksigner"));
    signer
        .arg("sign")
        .arg("--ks")
        .arg(&signing.keystore)
        .arg("--ks-key-alias")
        .arg(&signing.key_alias);
    if signing.release {
        signer
            .args([
                "--ks-pass",
                "env:FLUX_ANDROID_KEYSTORE_PASSWORD",
                "--key-pass",
                "env:FLUX_ANDROID_KEY_PASSWORD",
            ])
            .env("FLUX_ANDROID_KEYSTORE_PASSWORD", &signing.store_password)
            .env("FLUX_ANDROID_KEY_PASSWORD", &signing.key_password);
    } else {
        signer.args(["--ks-pass", "pass:android", "--key-pass", "pass:android"]);
    }
    signer.arg("--out").arg(output).arg(&aligned);
    run_checked(&mut signer, "apksigner")?;
    run_checked(
        Command::new(toolchain.build_tools.join("apksigner"))
            .arg("verify")
            .arg(output),
        "apksigner verify",
    )?;
    let _ = fs::remove_dir_all(&staging);
    Ok(())
}

fn android_manifest_xml(
    manifest: &fluxc::project::PackageManifest,
    mode: BuildMode,
    c_source: &str,
) -> String {
    let application_id = xml_escape(&manifest.android.application_id);
    let label = xml_escape(&manifest.name);
    let version = xml_escape(manifest.version.as_deref().unwrap_or("0.0.0"));
    let mut permissions = manifest.android.permissions.clone();
    if c_source.contains("flux__android_vibrate(") {
        permissions.push("android.permission.VIBRATE".to_string());
    }
    if c_source.contains("flux__android_start_microphone_recording(") {
        permissions.push("android.permission.RECORD_AUDIO".to_string());
    }
    if c_source.contains("flux__android_notify(")
        || c_source.contains("flux__android_notify_url_action(")
        || c_source.contains("flux__android_notification_permission_granted(")
        || c_source.contains("flux__android_request_notification_permission(")
    {
        permissions.push("android.permission.POST_NOTIFICATIONS".to_string());
    }
    permissions.sort();
    permissions.dedup();
    let permission_xml = permissions
        .iter()
        .map(|permission| {
            format!(
                "    <uses-permission android:name=\"{}\" />\n",
                xml_escape(permission)
            )
        })
        .collect::<String>();
    let generated_activity = android_has_generated_activity(c_source);
    let generated_job_service = android_has_generated_job_service(c_source);
    let has_code = if android_has_generated_java(c_source) {
        "true"
    } else {
        "false"
    };
    let activity_name = if generated_activity {
        "app.flux.runtime.FluxActivity"
    } else {
        "android.app.NativeActivity"
    };
    let activity_config = if generated_activity {
        " android:configChanges=\"orientation|screenSize|smallestScreenSize|screenLayout|density|uiMode|fontScale|keyboard|keyboardHidden|navigation\""
    } else {
        ""
    };
    let native_activity_metadata = if generated_activity {
        ""
    } else {
        "            <meta-data android:name=\"android.app.lib_name\" android:value=\"flux\" />\n"
    };
    let deep_link_xml = manifest
        .android
        .deep_links
        .iter()
        .map(|deep_link| android_deep_link_intent_filter_xml(deep_link))
        .collect::<String>();
    let activity_launch_mode = if manifest.android.deep_links.is_empty() {
        " android:enableOnBackInvokedCallback=\"true\""
    } else {
        " android:enableOnBackInvokedCallback=\"true\" android:launchMode=\"singleTop\""
    };
    let background_service_xml = if generated_job_service {
        "        <service android:name=\"app.flux.runtime.FluxJobService\" android:permission=\"android.permission.BIND_JOB_SERVICE\" android:exported=\"false\" />\n"
    } else {
        ""
    };
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<manifest xmlns:android=\"http://schemas.android.com/apk/res/android\" package=\"{application_id}\" android:versionCode=\"{}\" android:versionName=\"{version}\">\n    <uses-sdk android:minSdkVersion=\"{}\" android:targetSdkVersion=\"{}\" />\n{permission_xml}    <application android:label=\"{label}\" android:hasCode=\"{has_code}\" android:extractNativeLibs=\"true\" android:debuggable=\"{}\">\n        <activity android:name=\"{activity_name}\" android:exported=\"true\"{activity_launch_mode}{activity_config}>\n{native_activity_metadata}            <intent-filter>\n                <action android:name=\"android.intent.action.MAIN\" />\n                <category android:name=\"android.intent.category.LAUNCHER\" />\n            </intent-filter>\n{deep_link_xml}        </activity>\n{background_service_xml}    </application>\n</manifest>\n",
        manifest.android.version_code,
        manifest.android.min_sdk,
        manifest.android.target_sdk,
        if mode == BuildMode::Debug {
            "true"
        } else {
            "false"
        },
    )
}

fn android_deep_link_intent_filter_xml(uri: &str) -> String {
    let (scheme, rest) = uri
        .split_once("://")
        .expect("deep links are validated while reading flux.toml");
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    let path = (!path.is_empty()).then(|| format!(" android:pathPrefix=\"/{}\"", xml_escape(path)));
    format!(
        "            <intent-filter>\n                <action android:name=\"android.intent.action.VIEW\" />\n                <category android:name=\"android.intent.category.DEFAULT\" />\n                <category android:name=\"android.intent.category.BROWSABLE\" />\n                <data android:scheme=\"{}\" android:host=\"{}\"{} />\n            </intent-filter>\n",
        xml_escape(scheme),
        xml_escape(host),
        path.as_deref().unwrap_or("")
    )
}

fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn find_android_sdk() -> Result<PathBuf, CliError> {
    for variable in ["FLUX_ANDROID_SDK", "ANDROID_SDK_ROOT", "ANDROID_HOME"] {
        if let Some(path) = env::var_os(variable).map(PathBuf::from)
            && path.join("platforms").is_dir()
            && path.join("build-tools").is_dir()
        {
            return Ok(path);
        }
    }
    let fallback = PathBuf::from("/opt/android-sdk");
    if fallback.join("platforms").is_dir() && fallback.join("build-tools").is_dir() {
        return Ok(fallback);
    }
    Err(CliError::Message(
        "Android SDK not found; set FLUX_ANDROID_SDK or ANDROID_SDK_ROOT".to_string(),
    ))
}

fn find_android_ndk(sdk: &Path) -> Result<PathBuf, CliError> {
    for variable in ["FLUX_ANDROID_NDK", "ANDROID_NDK_HOME", "ANDROID_NDK_ROOT"] {
        if let Some(path) = env::var_os(variable).map(PathBuf::from)
            && path
                .join("toolchains/llvm/prebuilt/linux-x86_64/bin")
                .is_dir()
        {
            return Ok(path);
        }
    }
    let mut roots = vec![sdk.join("ndk")];
    if let Some(home) = env::var_os("HOME") {
        roots.push(PathBuf::from(home).join(".config/android/ndk"));
    }
    for root in roots {
        if let Some(path) = latest_directory_matching(&root, |path| {
            path.join("toolchains/llvm/prebuilt/linux-x86_64/bin")
                .is_dir()
        }) {
            return Ok(path);
        }
    }
    Err(CliError::Message(
        "Android NDK not found; set FLUX_ANDROID_NDK or ANDROID_NDK_HOME".to_string(),
    ))
}

fn find_android_build_tools(sdk: &Path) -> Result<PathBuf, CliError> {
    latest_directory_matching(&sdk.join("build-tools"), |path| {
        path.join("aapt2").is_file()
            && path.join("zipalign").is_file()
            && path.join("apksigner").is_file()
            && path.join("d8").is_file()
    })
    .ok_or_else(|| {
        CliError::Message(
            "Android build-tools with aapt2/zipalign/apksigner/d8 were not found".to_string(),
        )
    })
}

fn find_android_bundletool() -> Result<PathBuf, CliError> {
    for variable in ["FLUX_ANDROID_BUNDLETOOL", "BUNDLETOOL_JAR"] {
        if let Some(path) = env::var_os(variable).map(PathBuf::from)
            && path.is_file()
        {
            return Ok(path);
        }
    }
    let mut roots = Vec::new();
    if let Some(data_home) = env::var_os("XDG_DATA_HOME") {
        roots.push(PathBuf::from(data_home).join("flux"));
    }
    if let Some(home) = env::var_os("HOME") {
        roots.push(PathBuf::from(home).join(".local/share/flux"));
    }
    for root in roots {
        if let Some(path) = latest_file_matching(&root, |path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("bundletool") && name.ends_with(".jar"))
        }) {
            return Ok(path);
        }
    }
    Err(CliError::Message(
        "Android AAB builds require bundletool; set FLUX_ANDROID_BUNDLETOOL to bundletool-all-<version>.jar"
            .to_string(),
    ))
}

fn latest_directory_matching(root: &Path, predicate: impl Fn(&Path) -> bool) -> Option<PathBuf> {
    let mut entries = fs::read_dir(root)
        .ok()?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_dir() && predicate(path))
        .collect::<Vec<_>>();
    entries.sort();
    entries.pop()
}

fn latest_file_matching(root: &Path, predicate: impl Fn(&Path) -> bool) -> Option<PathBuf> {
    let mut entries = fs::read_dir(root)
        .ok()?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_file() && predicate(path))
        .collect::<Vec<_>>();
    entries.sort();
    entries.pop()
}

fn android_signing_config(
    manifest: &fluxc::project::PackageManifest,
    mode: BuildMode,
) -> Result<AndroidSigningConfig, CliError> {
    if mode == BuildMode::Release
        && let (Some(keystore), Some(key_alias)) = (
            manifest.android.keystore.as_ref(),
            manifest.android.key_alias.as_ref(),
        )
    {
        if !keystore.is_file() {
            return Err(CliError::Message(format!(
                "Android release keystore '{}' does not exist or is not a file",
                keystore.display()
            )));
        }
        let store_password = env::var_os("FLUX_ANDROID_KEYSTORE_PASSWORD").ok_or_else(|| {
            CliError::Message(
                "Android release signing requires FLUX_ANDROID_KEYSTORE_PASSWORD; signing credentials are not stored in flux.toml"
                    .to_string(),
            )
        })?;
        let key_password =
            env::var_os("FLUX_ANDROID_KEY_PASSWORD").unwrap_or_else(|| store_password.clone());
        return Ok(AndroidSigningConfig {
            keystore: keystore.clone(),
            key_alias: key_alias.clone(),
            store_password,
            key_password,
            release: true,
        });
    }

    Ok(AndroidSigningConfig {
        keystore: android_debug_keystore()?,
        key_alias: "flux".to_string(),
        store_password: std::ffi::OsString::from("android"),
        key_password: std::ffi::OsString::from("android"),
        release: false,
    })
}

fn android_debug_keystore() -> Result<PathBuf, CliError> {
    let root = native_build_cache_dir()
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("android");
    fs::create_dir_all(&root)
        .map_err(|error| format!("failed to create Android signing cache: {error}"))?;
    let path = root.join("debug.keystore");
    if path.is_file() {
        return Ok(path);
    }
    run_checked(
        Command::new("keytool")
            .args([
                "-genkeypair",
                "-storepass",
                "android",
                "-keypass",
                "android",
                "-alias",
                "flux",
                "-keyalg",
                "RSA",
                "-keysize",
                "2048",
                "-validity",
                "10000",
                "-dname",
                "CN=Flux Development,O=Flux,C=NZ",
            ])
            .arg("-keystore")
            .arg(&path),
        "keytool",
    )?;
    Ok(path)
}

fn output_with_timeout(
    command: &mut Command,
    timeout: Duration,
) -> io::Result<Option<std::process::Output>> {
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command.spawn()?;
    let started = Instant::now();
    loop {
        if child.try_wait()?.is_some() {
            return child.wait_with_output().map(Some);
        }
        if started.elapsed() >= timeout {
            let _ = child.kill();
            let _ = child.wait();
            return Ok(None);
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn run_checked_with_timeout(
    command: &mut Command,
    label: &str,
    timeout: Duration,
) -> Result<(), CliError> {
    let output = output_with_timeout(command, timeout)
        .map_err(|error| format!("failed to launch {label}: {error}"))?
        .ok_or_else(|| {
            CliError::Message(format!(
                "{label} timed out after {} seconds",
                timeout.as_secs()
            ))
        })?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    Err(CliError::Message(format!(
        "{label} failed:\n{}{}",
        stderr,
        if stdout.trim().is_empty() {
            String::new()
        } else {
            format!("\n{stdout}")
        }
    )))
}

fn run_checked(command: &mut Command, label: &str) -> Result<(), CliError> {
    let output = command
        .output()
        .map_err(|error| format!("failed to launch {label}: {error}"))?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    Err(CliError::Message(format!(
        "{label} failed:\n{}{}",
        stderr,
        if stdout.trim().is_empty() {
            String::new()
        } else {
            format!("\n{stdout}")
        }
    )))
}

fn default_binary_path(source: &Path) -> PathBuf {
    let mut path = source.with_extension("");
    if cfg!(windows) {
        path.set_extension("exe");
    }
    path
}

fn native_package_config_for_target(
    target: &Path,
) -> Result<Option<fluxc::project::NativePackageConfig>, CliError> {
    let manifest_path = if target.is_dir() {
        Some(target.join("flux.toml"))
    } else if target.file_name().and_then(|name| name.to_str()) == Some("flux.toml") {
        Some(target.to_path_buf())
    } else {
        None
    };
    let Some(manifest_path) = manifest_path else {
        return Ok(None);
    };
    fluxc::project::read_manifest(&manifest_path)
        .map(|manifest| Some(manifest.native))
        .map_err(|diagnostics| {
            CliError::Message(
                diagnostics
                    .into_iter()
                    .map(|diagnostic| diagnostic.to_string())
                    .collect::<Vec<_>>()
                    .join("\n"),
            )
        })
}

fn build_development_native(
    c_source: &str,
    output: &Path,
    mode: BuildMode,
    native_package: Option<&fluxc::project::NativePackageConfig>,
) -> Result<(), String> {
    let c_source = format!("#define FLUX_DEVELOPMENT_RELOAD 1\n{c_source}");
    build_native(&c_source, output, mode, native_package)
}

fn build_native(
    c_source: &str,
    output: &Path,
    mode: BuildMode,
    native_package: Option<&fluxc::project::NativePackageConfig>,
) -> Result<(), String> {
    build_native_configured(
        c_source,
        output,
        mode,
        NativeInstrumentation::None,
        &NativeTargetOptions::default(),
        native_package,
        false,
    )
}

fn build_native_instrumented(
    c_source: &str,
    output: &Path,
    mode: BuildMode,
    instrumentation: NativeInstrumentation,
    native_package: Option<&fluxc::project::NativePackageConfig>,
) -> Result<(), String> {
    build_native_configured(
        c_source,
        output,
        mode,
        instrumentation,
        &NativeTargetOptions::default(),
        native_package,
        false,
    )
}

fn native_clang_link_args(
    mode: BuildMode,
    native_target: &NativeTargetOptions,
) -> Vec<&'static str> {
    let mut args = mode.clang_link_args().to_vec();
    if mode == BuildMode::Release
        && native_target.codegen_target() == fluxc::codegen::NativeTarget::Windows
    {
        args.push("-fuse-ld=lld");
    }
    args
}

fn windows_native_system_libraries(c_source: &str) -> Vec<&'static str> {
    let mut libraries = Vec::new();
    if c_source.contains("CreateWindowExA(")
        || c_source.contains("CreateWindowExW(")
        || c_source.contains("OpenClipboard(")
        || c_source.contains("SetMenu(")
        || c_source.contains("MessageBoxW(")
        || c_source.contains("GetSystemMetrics(")
    {
        libraries.push("-luser32");
    }
    if c_source.contains("GetDeviceCaps(") {
        libraries.push("-lgdi32");
    }
    if c_source.contains("InitCommonControlsEx(")
        || c_source.contains("SetWindowSubclass(")
        || c_source.contains("DefSubclassProc(")
    {
        libraries.push("-lcomctl32");
    }
    if c_source.contains("GetOpenFileNameW(") || c_source.contains("GetSaveFileNameW(") {
        libraries.push("-lcomdlg32");
    }
    if c_source.contains("Shell_NotifyIconW(")
        || c_source.contains("SHBrowseForFolderW(")
        || c_source.contains("ShellExecuteW(")
    {
        libraries.push("-lshell32");
    }
    if c_source.contains("CoTaskMemFree(")
        || c_source.contains("CoCreateInstance(")
        || c_source.contains("DoDragDrop(")
        || c_source.contains("RegisterDragDrop(")
    {
        libraries.push("-lole32");
    }
    if c_source.contains("CredWriteW(")
        || c_source.contains("CredReadW(")
        || c_source.contains("CredDeleteW(")
    {
        libraries.push("-ladvapi32");
    }
    libraries
}

fn partition_native_c_by_source(c_source: &str) -> Option<Vec<String>> {
    let lines = c_source.split_inclusive('\n').collect::<Vec<_>>();
    let first_source_line = lines
        .iter()
        .position(|line| native_source_line_path(line).is_some())?;
    let mut prefix = lines[..first_source_line].concat();
    let mut shared_runtime_unit = None;
    if !native_prefix_is_module_partition_safe(&prefix) {
        let (partition_prefix, runtime_unit) = partition_native_shared_runtime(&prefix)?;
        prefix = partition_prefix;
        shared_runtime_unit = Some(runtime_unit);
    }
    if !native_prefix_is_module_partition_safe(&prefix) {
        return None;
    }
    let mut order = Vec::new();
    let mut bodies = BTreeMap::<String, String>::new();
    let mut current = None::<String>;
    for line in &lines[first_source_line..] {
        if line.trim_start().starts_with("#line ") {
            current = Some(native_source_line_path(line)?.to_string());
        }
        let source = current.as_ref()?;
        if !bodies.contains_key(source) {
            order.push(source.clone());
        }
        bodies.entry(source.clone()).or_default().push_str(line);
    }

    let async_definitions = bodies
        .iter()
        .map(|(source, body)| {
            let definitions = body
                .lines()
                .filter(|line| line.trim_start().starts_with("static ") && line.contains('{'))
                .filter_map(native_function_helper_symbol)
                .filter(|symbol| symbol.starts_with("flux__async_"))
                .map(str::to_string)
                .collect::<BTreeSet<_>>();
            (source.clone(), definitions)
        })
        .collect::<BTreeMap<_, _>>();
    let all_async_definitions = async_definitions
        .values()
        .flat_map(|definitions| definitions.iter().cloned())
        .collect::<BTreeSet<_>>();
    let cross_source_async_helpers = bodies
        .iter()
        .flat_map(|(source, body)| {
            let local_definitions = &async_definitions[source];
            native_partition_symbols(body)
                .filter(|symbol| {
                    symbol.starts_with("flux__async_")
                        && all_async_definitions.contains(*symbol)
                        && !local_definitions.contains(*symbol)
                })
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .collect::<BTreeSet<_>>();
    if !cross_source_async_helpers.is_empty() {
        prefix = externalize_native_function_linkage(&prefix, &cross_source_async_helpers);
        if let Some(runtime_unit) = shared_runtime_unit.as_mut() {
            *runtime_unit =
                externalize_native_function_linkage(runtime_unit, &cross_source_async_helpers);
        }
    }

    if order.len() < 2 {
        let source = order.first()?;
        let body = bodies.remove(source)?;
        let mut units =
            partition_native_single_source_functions(&prefix, &body, &cross_source_async_helpers)?;
        if let Some(runtime_unit) = shared_runtime_unit {
            units.push(runtime_unit);
        }
        return Some(units);
    }

    let mut units = Vec::new();
    for source in order {
        let body = bodies.remove(&source)?;
        if let Some(function_units) =
            partition_native_single_source_functions(&prefix, &body, &cross_source_async_helpers)
        {
            units.extend(function_units);
            continue;
        }
        let mut unit = String::with_capacity(prefix.len() + body.len());
        unit.push_str(&prefix);
        unit.push_str(&body);
        units.push(unit);
    }
    if let Some(runtime_unit) = shared_runtime_unit {
        units.push(runtime_unit);
    }
    Some(units)
}

fn partition_native_shared_runtime(prefix: &str) -> Option<(String, String)> {
    const SQLITE_SLOTS: &str =
        "static struct flux__sqlite_slot flux__sqlite_slots[FLUX__SQLITE_MAX_DATABASES];";
    const SQLITE_SHARED_SLOTS: &str = "extern struct flux__sqlite_slot flux__sqlite_slots[FLUX__SQLITE_MAX_DATABASES];\nextern bool flux__sqlite_cleanup_registered;";
    const SQLITE_REGISTERED: &str =
        "    static bool registered = false;\n    if (registered) return;\n    registered = true;";
    const SQLITE_SHARED_REGISTERED: &str = "    if (flux__sqlite_cleanup_registered) return;\n    flux__sqlite_cleanup_registered = true;";
    const NET_SOCKETS: &str = "static int flux__net_owned_sockets[256];";
    const NET_SOCKET_COUNT: &str = "static size_t flux__net_owned_socket_count = 0;";
    const NET_REGISTERED: &str = "static bool flux__net_owned_sockets_registered = false;";
    const NET_SOCKET_LOCK: &str =
        "static atomic_flag flux__net_owned_sockets_lock = ATOMIC_FLAG_INIT;";
    const TLS_SLOTS: &str = "static struct flux__tls_slot flux__tls_slots[64];";
    const TLS_RESUMPTION_SLOTS: &str =
        "static struct flux__tls_resumption_slot flux__tls_resumption_slots[64];";
    const TLS_REGISTERED: &str = "static bool flux__tls_cleanup_registered = false;";
    const WEBSOCKET_SESSIONS: &str =
        "static struct flux__websocket_session_role flux__websocket_sessions[256];";
    const WEBSOCKET_SESSION_COUNT: &str = "static size_t flux__websocket_session_count = 0;";
    const WEBSOCKET_SESSIONS_LOCK: &str =
        "static atomic_flag flux__websocket_sessions_lock = ATOMIC_FLAG_INIT;";
    const LINUX_SECURE_SCHEMA: &str = "static const SecretSchema flux__linux_secure_schema = { .name = \"app.flux.secure\", .flags = SECRET_SCHEMA_NONE, .attributes = { { \"application\", SECRET_SCHEMA_ATTRIBUTE_STRING }, { \"key\", SECRET_SCHEMA_ATTRIBUTE_STRING }, { NULL, 0 } } };";
    const MENU_CALLBACKS: &str =
        "static void (*flux__menu_callbacks[FLUX_MENU_MAX_TOP_LEVEL])(int64_t) = {0};";
    const MENU_COUNT: &str = "static int64_t flux__menu_count = 0;";
    const MENU_BAR: &str = "static GtkWidget *flux__menu_bar = NULL;";
    const MENU_ROOT: &str = "static GMenu *flux__menu_root = NULL;";
    const MENU_ACTION: &str = "static GSimpleAction *flux__menu_action = NULL;";
    const TRAY_CALLBACK: &str = "static void (*flux__tray_callback)(void) = NULL;";
    const TRAY_CONNECTION: &str = "static GDBusConnection *flux__tray_connection = NULL;";
    const TRAY_NODE: &str = "static GDBusNodeInfo *flux__tray_node = NULL;";
    const TRAY_REGISTRATION: &str = "static guint flux__tray_registration = 0;";
    const TRAY_TITLE: &str = "static char *flux__tray_title = NULL;";
    const TRAY_ICON: &str = "static char *flux__tray_icon = NULL;";
    const TRAY_VTABLE: &str = "static const GDBusInterfaceVTable flux__tray_vtable = { flux__tray_method_call, flux__tray_get_property, NULL };";
    const TIME_ZONE_TRANSACTION_LOCK: &str =
        "static volatile int flux_time_zone_transaction_lock = 0;";
    const CHANNEL_REGISTRY_MUTEX: &str =
        "static pthread_mutex_t flux__channel_registry_mutex = PTHREAD_MUTEX_INITIALIZER;";
    const CHANNEL_HEAD: &str = "static struct flux__channel_state *flux__channel_head = NULL;";
    const CHANNEL_NEXT_ID: &str = "static int64_t flux__channel_next_id = INT64_C(1);";
    const WORKER_MUTEX: &str =
        "static pthread_mutex_t flux__worker_mutex = PTHREAD_MUTEX_INITIALIZER;";
    const WORKER_CHANGED: &str =
        "static pthread_cond_t flux__worker_changed = PTHREAD_COND_INITIALIZER;";
    const WORKER_HEAD: &str = "static struct flux__worker_state *flux__worker_head = NULL;";
    const WORKER_NEXT_ID: &str = "static int64_t flux__worker_next_id = INT64_C(1);";
    const WORKER_NEXT_SCOPE_ID: &str = "static int64_t flux__worker_next_scope_id = INT64_C(-1);";
    const WORKER_CURRENT_ID: &str =
        "static _Thread_local int64_t flux__worker_current_id = INT64_C(0);";
    const WORKER_CURRENT_ERROR: &str =
        "static _Thread_local const char *flux__worker_current_error = NULL;";
    const TEST_CLOCK_MUTEX: &str =
        "static pthread_mutex_t flux__test_clock_mutex = PTHREAD_MUTEX_INITIALIZER;";
    const TEST_CLOCK_CHANGED: &str =
        "static pthread_cond_t flux__test_clock_changed = PTHREAD_COND_INITIALIZER;";
    const TEST_CLOCK_MILLIS: &str = "static int64_t flux__test_clock_millis = 0;";
    const PROCESS_TERMINATION_FLAG: &str =
        "static volatile sig_atomic_t flux__process_termination_flag = 0;";
    const PROCESS_TERMINATION_HANDLERS_INSTALLED: &str =
        "static bool flux__process_termination_handlers_installed = false;";
    const DEBUG_TASK_MUTEX: &str =
        "static pthread_mutex_t flux__debug_task_mutex = PTHREAD_MUTEX_INITIALIZER;";
    const DEBUG_TASK_HEAD: &str =
        "static struct flux__debug_task_record *flux__debug_task_head = NULL;";
    const LOCALE_LANGUAGE_BUFFER: &str =
        "static _Thread_local char flux__locale_language_buffer[32];";
    const LOCALE_REGION_BUFFER: &str = "static _Thread_local char flux__locale_region_buffer[32];";
    const JSON_CAPTURE_VALUE: &str = "static _Thread_local const char *flux__json_capture_value;";
    const JSON_TOKEN_BUFFER: &str = "static _Thread_local char flux__json_token_buffer[65537];";
    const JSON_CAPTURE_BUFFER: &str =
        "static _Thread_local char flux__json_capture_buffer[393217];";

    let mut partition_prefix = prefix.to_string();
    let mut definitions = String::new();
    let mut isolated = false;

    if prefix.contains(SQLITE_SLOTS) && prefix.contains(SQLITE_REGISTERED) {
        partition_prefix = partition_prefix
            .replacen(SQLITE_SLOTS, SQLITE_SHARED_SLOTS, 1)
            .replacen(SQLITE_REGISTERED, SQLITE_SHARED_REGISTERED, 1);
        definitions.push_str(
            "\nstruct flux__sqlite_slot flux__sqlite_slots[FLUX__SQLITE_MAX_DATABASES];\nbool flux__sqlite_cleanup_registered = false;\n",
        );
        isolated = true;
    }

    if prefix.contains(NET_SOCKETS)
        && prefix.contains(NET_SOCKET_COUNT)
        && prefix.contains(NET_REGISTERED)
        && prefix.contains(NET_SOCKET_LOCK)
    {
        partition_prefix = partition_prefix
            .replacen(NET_SOCKETS, "extern int flux__net_owned_sockets[256];", 1)
            .replacen(
                NET_SOCKET_COUNT,
                "extern size_t flux__net_owned_socket_count;",
                1,
            )
            .replacen(
                NET_REGISTERED,
                "extern bool flux__net_owned_sockets_registered;",
                1,
            )
            .replacen(
                NET_SOCKET_LOCK,
                "extern atomic_flag flux__net_owned_sockets_lock;",
                1,
            );
        definitions.push_str(
            "\nint flux__net_owned_sockets[256];\nsize_t flux__net_owned_socket_count = 0;\nbool flux__net_owned_sockets_registered = false;\natomic_flag flux__net_owned_sockets_lock = ATOMIC_FLAG_INIT;\n",
        );
        isolated = true;
    }

    if prefix.contains(TLS_SLOTS)
        && prefix.contains(TLS_RESUMPTION_SLOTS)
        && prefix.contains(TLS_REGISTERED)
    {
        partition_prefix = partition_prefix
            .replacen(
                TLS_SLOTS,
                "extern struct flux__tls_slot flux__tls_slots[64];",
                1,
            )
            .replacen(
                TLS_RESUMPTION_SLOTS,
                "extern struct flux__tls_resumption_slot flux__tls_resumption_slots[64];",
                1,
            )
            .replacen(
                TLS_REGISTERED,
                "extern bool flux__tls_cleanup_registered;",
                1,
            );
        definitions.push_str(
            "\nstruct flux__tls_slot flux__tls_slots[64];\nstruct flux__tls_resumption_slot flux__tls_resumption_slots[64];\nbool flux__tls_cleanup_registered = false;\n",
        );
        isolated = true;
    }

    if prefix.contains(WEBSOCKET_SESSIONS)
        && prefix.contains(WEBSOCKET_SESSION_COUNT)
        && prefix.contains(WEBSOCKET_SESSIONS_LOCK)
    {
        partition_prefix = partition_prefix
            .replacen(
                WEBSOCKET_SESSIONS,
                "extern struct flux__websocket_session_role flux__websocket_sessions[256];",
                1,
            )
            .replacen(
                WEBSOCKET_SESSION_COUNT,
                "extern size_t flux__websocket_session_count;",
                1,
            )
            .replacen(
                WEBSOCKET_SESSIONS_LOCK,
                "extern atomic_flag flux__websocket_sessions_lock;",
                1,
            );
        definitions.push_str(
            "
struct flux__websocket_session_role flux__websocket_sessions[256];
size_t flux__websocket_session_count = 0;
atomic_flag flux__websocket_sessions_lock = ATOMIC_FLAG_INIT;
",
        );
        isolated = true;
    }

    if prefix.contains(LINUX_SECURE_SCHEMA) {
        partition_prefix = partition_prefix.replacen(
            LINUX_SECURE_SCHEMA,
            "extern const SecretSchema flux__linux_secure_schema;",
            1,
        );
        definitions.push_str(
            "\nconst SecretSchema flux__linux_secure_schema = { .name = \"app.flux.secure\", .flags = SECRET_SCHEMA_NONE, .attributes = { { \"application\", SECRET_SCHEMA_ATTRIBUTE_STRING }, { \"key\", SECRET_SCHEMA_ATTRIBUTE_STRING }, { NULL, 0 } } };\n",
        );
        isolated = true;
    }

    if prefix.contains(MENU_CALLBACKS)
        && prefix.contains(MENU_COUNT)
        && prefix.contains(MENU_BAR)
        && prefix.contains(MENU_ROOT)
        && prefix.contains(MENU_ACTION)
    {
        partition_prefix = partition_prefix
            .replacen(
                MENU_CALLBACKS,
                "extern void (*flux__menu_callbacks[FLUX_MENU_MAX_TOP_LEVEL])(int64_t);",
                1,
            )
            .replacen(MENU_COUNT, "extern int64_t flux__menu_count;", 1)
            .replacen(MENU_BAR, "extern GtkWidget *flux__menu_bar;", 1)
            .replacen(MENU_ROOT, "extern GMenu *flux__menu_root;", 1)
            .replacen(MENU_ACTION, "extern GSimpleAction *flux__menu_action;", 1);
        definitions.push_str(
            "\nvoid (*flux__menu_callbacks[FLUX_MENU_MAX_TOP_LEVEL])(int64_t) = {0};\nint64_t flux__menu_count = 0;\nGtkWidget *flux__menu_bar = NULL;\nGMenu *flux__menu_root = NULL;\nGSimpleAction *flux__menu_action = NULL;\n",
        );
        isolated = true;
    }

    if prefix.contains(TRAY_CALLBACK)
        && prefix.contains(TRAY_CONNECTION)
        && prefix.contains(TRAY_NODE)
        && prefix.contains(TRAY_REGISTRATION)
        && prefix.contains(TRAY_TITLE)
        && prefix.contains(TRAY_ICON)
        && prefix.contains(TRAY_VTABLE)
    {
        partition_prefix = partition_prefix
            .replacen(
                TRAY_CALLBACK,
                "extern void (*flux__tray_callback)(void);",
                1,
            )
            .replacen(
                TRAY_CONNECTION,
                "extern GDBusConnection *flux__tray_connection;",
                1,
            )
            .replacen(TRAY_NODE, "extern GDBusNodeInfo *flux__tray_node;", 1)
            .replacen(
                TRAY_REGISTRATION,
                "extern guint flux__tray_registration;",
                1,
            )
            .replacen(TRAY_TITLE, "extern char *flux__tray_title;", 1)
            .replacen(TRAY_ICON, "extern char *flux__tray_icon;", 1)
            .replacen(
                TRAY_VTABLE,
                "extern const GDBusInterfaceVTable flux__tray_vtable;",
                1,
            );
        definitions.push_str(
            "\nvoid (*flux__tray_callback)(void) = NULL;\nGDBusConnection *flux__tray_connection = NULL;\nGDBusNodeInfo *flux__tray_node = NULL;\nguint flux__tray_registration = 0;\nchar *flux__tray_title = NULL;\nchar *flux__tray_icon = NULL;\nconst GDBusInterfaceVTable flux__tray_vtable = { flux__tray_method_call, flux__tray_get_property, NULL };\n",
        );
        isolated = true;
    }

    if prefix.contains(TIME_ZONE_TRANSACTION_LOCK) {
        partition_prefix = partition_prefix.replacen(
            TIME_ZONE_TRANSACTION_LOCK,
            "extern volatile int flux_time_zone_transaction_lock;",
            1,
        );
        definitions.push_str(
            "\n#if defined(__GLIBC__)\nvolatile int flux_time_zone_transaction_lock = 0;\n#endif\n",
        );
        isolated = true;
    }

    if prefix.contains(CHANNEL_REGISTRY_MUTEX)
        && prefix.contains(CHANNEL_HEAD)
        && prefix.contains(CHANNEL_NEXT_ID)
    {
        partition_prefix = partition_prefix
            .replacen(
                CHANNEL_REGISTRY_MUTEX,
                "extern pthread_mutex_t flux__channel_registry_mutex;",
                1,
            )
            .replacen(
                CHANNEL_HEAD,
                "extern struct flux__channel_state *flux__channel_head;",
                1,
            )
            .replacen(CHANNEL_NEXT_ID, "extern int64_t flux__channel_next_id;", 1);
        definitions.push_str(
            "\npthread_mutex_t flux__channel_registry_mutex = PTHREAD_MUTEX_INITIALIZER;\nstruct flux__channel_state *flux__channel_head = NULL;\nint64_t flux__channel_next_id = INT64_C(1);\n",
        );
        isolated = true;
    }

    if prefix.contains(WORKER_MUTEX)
        && prefix.contains(WORKER_HEAD)
        && prefix.contains(WORKER_NEXT_ID)
        && prefix.contains(WORKER_NEXT_SCOPE_ID)
        && prefix.contains(WORKER_CURRENT_ID)
        && prefix.contains(WORKER_CURRENT_ERROR)
    {
        partition_prefix = partition_prefix
            .replacen(
                WORKER_MUTEX,
                "extern pthread_mutex_t flux__worker_mutex;",
                1,
            )
            .replacen(
                WORKER_HEAD,
                "extern struct flux__worker_state *flux__worker_head;",
                1,
            )
            .replacen(WORKER_NEXT_ID, "extern int64_t flux__worker_next_id;", 1)
            .replacen(
                WORKER_NEXT_SCOPE_ID,
                "extern int64_t flux__worker_next_scope_id;",
                1,
            )
            .replacen(
                WORKER_CURRENT_ID,
                "extern _Thread_local int64_t flux__worker_current_id;",
                1,
            )
            .replacen(
                WORKER_CURRENT_ERROR,
                "extern _Thread_local const char *flux__worker_current_error;",
                1,
            );
        definitions.push_str(
            "\npthread_mutex_t flux__worker_mutex = PTHREAD_MUTEX_INITIALIZER;\nstruct flux__worker_state *flux__worker_head = NULL;\nint64_t flux__worker_next_id = INT64_C(1);\nint64_t flux__worker_next_scope_id = INT64_C(-1);\n_Thread_local int64_t flux__worker_current_id = INT64_C(0);\n_Thread_local const char *flux__worker_current_error = NULL;\n",
        );
        if prefix.contains(WORKER_CHANGED) {
            partition_prefix = partition_prefix.replacen(
                WORKER_CHANGED,
                "extern pthread_cond_t flux__worker_changed;",
                1,
            );
            definitions
                .push_str("pthread_cond_t flux__worker_changed = PTHREAD_COND_INITIALIZER;\n");
        }
        isolated = true;
    }

    if prefix.contains(TEST_CLOCK_MILLIS) {
        partition_prefix = partition_prefix.replacen(
            TEST_CLOCK_MILLIS,
            "extern int64_t flux__test_clock_millis;",
            1,
        );
        definitions.push_str("\nint64_t flux__test_clock_millis = 0;\n");
        if prefix.contains(TEST_CLOCK_MUTEX) {
            partition_prefix = partition_prefix.replacen(
                TEST_CLOCK_MUTEX,
                "extern pthread_mutex_t flux__test_clock_mutex;",
                1,
            );
            definitions
                .push_str("pthread_mutex_t flux__test_clock_mutex = PTHREAD_MUTEX_INITIALIZER;\n");
        }
        if prefix.contains(TEST_CLOCK_CHANGED) {
            partition_prefix = partition_prefix.replacen(
                TEST_CLOCK_CHANGED,
                "extern pthread_cond_t flux__test_clock_changed;",
                1,
            );
            definitions
                .push_str("pthread_cond_t flux__test_clock_changed = PTHREAD_COND_INITIALIZER;\n");
        }
        isolated = true;
    }

    if prefix.contains(PROCESS_TERMINATION_FLAG)
        && prefix.contains(PROCESS_TERMINATION_HANDLERS_INSTALLED)
    {
        partition_prefix = partition_prefix
            .replacen(
                PROCESS_TERMINATION_FLAG,
                "extern volatile sig_atomic_t flux__process_termination_flag;",
                1,
            )
            .replacen(
                PROCESS_TERMINATION_HANDLERS_INSTALLED,
                "extern bool flux__process_termination_handlers_installed;",
                1,
            );
        definitions.push_str(
            "\nvolatile sig_atomic_t flux__process_termination_flag = 0;\nbool flux__process_termination_handlers_installed = false;\n",
        );
        isolated = true;
    }

    if prefix.contains(DEBUG_TASK_MUTEX) && prefix.contains(DEBUG_TASK_HEAD) {
        partition_prefix = partition_prefix
            .replacen(
                DEBUG_TASK_MUTEX,
                "extern pthread_mutex_t flux__debug_task_mutex;",
                1,
            )
            .replacen(
                DEBUG_TASK_HEAD,
                "extern struct flux__debug_task_record *flux__debug_task_head;",
                1,
            );
        definitions.push_str(
            "\n#ifdef FLUX_DEBUG_METADATA\npthread_mutex_t flux__debug_task_mutex = PTHREAD_MUTEX_INITIALIZER;\nstruct flux__debug_task_record *flux__debug_task_head = NULL;\n#endif\n",
        );
        isolated = true;
    }

    if prefix.contains(LOCALE_LANGUAGE_BUFFER) {
        partition_prefix = partition_prefix.replacen(
            LOCALE_LANGUAGE_BUFFER,
            "extern _Thread_local char flux__locale_language_buffer[32];",
            1,
        );
        definitions.push_str("\n_Thread_local char flux__locale_language_buffer[32];\n");
        isolated = true;
    }
    if prefix.contains(LOCALE_REGION_BUFFER) {
        partition_prefix = partition_prefix.replacen(
            LOCALE_REGION_BUFFER,
            "extern _Thread_local char flux__locale_region_buffer[32];",
            1,
        );
        definitions.push_str("_Thread_local char flux__locale_region_buffer[32];\n");
        isolated = true;
    }

    if prefix.contains(JSON_CAPTURE_VALUE) {
        partition_prefix = partition_prefix.replace(
            JSON_CAPTURE_VALUE,
            "extern _Thread_local const char *flux__json_capture_value;",
        );
        definitions.push_str("\n_Thread_local const char *flux__json_capture_value = NULL;\n");
        isolated = true;
    }
    if prefix.contains(JSON_TOKEN_BUFFER) {
        partition_prefix = partition_prefix.replace(
            JSON_TOKEN_BUFFER,
            "extern _Thread_local char flux__json_token_buffer[65537];",
        );
        definitions.push_str("_Thread_local char flux__json_token_buffer[65537];\n");
        isolated = true;
    }
    if prefix.contains(JSON_CAPTURE_BUFFER) {
        partition_prefix = partition_prefix.replace(
            JSON_CAPTURE_BUFFER,
            "extern _Thread_local char flux__json_capture_buffer[393217];",
        );
        definitions.push_str("_Thread_local char flux__json_capture_buffer[393217];\n");
        isolated = true;
    }

    isolated.then(|| {
        let mut runtime_unit = String::with_capacity(partition_prefix.len() + definitions.len());
        runtime_unit.push_str(&partition_prefix);
        runtime_unit.push_str(&definitions);
        (partition_prefix, runtime_unit)
    })
}

fn partition_native_single_source_functions(
    prefix: &str,
    body: &str,
    cross_source_async_helpers: &BTreeSet<String>,
) -> Option<Vec<String>> {
    let public_functions = prefix
        .lines()
        .filter(|line| !line.trim_start().starts_with("static inline "))
        .filter_map(native_flux_function_symbol)
        .map(str::to_string)
        .collect::<BTreeSet<_>>();
    let private_functions = prefix
        .lines()
        .filter(|line| line.trim_start().starts_with("static inline "))
        .filter_map(native_flux_function_symbol)
        .map(str::to_string)
        .collect::<BTreeSet<_>>();
    let function_helpers = prefix
        .lines()
        .filter_map(native_function_helper_symbol)
        .map(str::to_string)
        .collect::<BTreeSet<_>>();
    let known_functions = public_functions
        .union(&private_functions)
        .cloned()
        .chain(function_helpers.iter().cloned())
        .collect::<BTreeSet<_>>();
    if known_functions.is_empty() {
        return None;
    }

    let lines = body.split_inclusive('\n').collect::<Vec<_>>();
    let mut offsets = Vec::with_capacity(lines.len());
    let mut offset = 0usize;
    for line in &lines {
        offsets.push(offset);
        offset += line.len();
    }

    let mut definitions = BTreeMap::<String, (usize, usize)>::new();
    for (index, line) in lines.iter().enumerate() {
        if line.starts_with(char::is_whitespace) {
            continue;
        }
        let Some(symbol) = native_partition_symbol(line) else {
            continue;
        };
        if !known_functions.contains(symbol) {
            continue;
        }
        let Some(symbol_at) = line.find(symbol) else {
            continue;
        };
        let Some(open_at) = line.find('{') else {
            continue;
        };
        if open_at < symbol_at || line[..open_at].contains(';') {
            continue;
        }
        let definition_start = offsets[index];
        let open = definition_start + open_at;
        let Some(end) = native_c_block_end(body, open) else {
            return None;
        };
        let start = index
            .checked_sub(1)
            .filter(|previous| lines[*previous].trim_start().starts_with("#line "))
            .map_or(definition_start, |previous| offsets[previous]);
        definitions.insert(symbol.to_string(), (start, end));
    }

    let mut extractable = definitions.keys().cloned().collect::<BTreeSet<_>>();
    let internal_functions = private_functions
        .union(&function_helpers)
        .cloned()
        .collect::<BTreeSet<_>>();
    loop {
        let blocked = extractable
            .iter()
            .filter(|symbol| {
                let (start, end) = definitions[*symbol];
                let definition = &body[start..end];
                native_partition_symbols(definition).any(|dependency| {
                    let internal_dependency = internal_functions.contains(dependency)
                        || dependency.starts_with("flux__lambda_")
                        || dependency.starts_with("flux__bind_")
                        || dependency.starts_with("flux__async_");
                    internal_dependency
                        && !cross_source_async_helpers.contains(dependency)
                        && dependency != symbol.as_str()
                        && !extractable.contains(dependency)
                })
            })
            .cloned()
            .collect::<Vec<_>>();
        if blocked.is_empty() {
            break;
        }
        for symbol in blocked {
            extractable.remove(&symbol);
        }
    }
    if extractable.is_empty()
        || cross_source_async_helpers
            .iter()
            .any(|symbol| definitions.contains_key(symbol) && !extractable.contains(symbol))
    {
        return None;
    }

    let externalized_private = extractable
        .intersection(&internal_functions)
        .cloned()
        .collect::<BTreeSet<_>>();
    let externalized_prefix_functions = externalized_private
        .iter()
        .cloned()
        .chain(cross_source_async_helpers.iter().cloned())
        .collect::<BTreeSet<_>>();
    let shared_prefix = externalize_native_function_linkage(prefix, &externalized_prefix_functions);
    let mut ranges = extractable
        .iter()
        .filter_map(|symbol| {
            definitions
                .get(symbol)
                .copied()
                .map(|(start, end)| (start, end, symbol.clone()))
        })
        .collect::<Vec<_>>();
    ranges.sort_by_key(|(start, _, _)| *start);
    if ranges.windows(2).any(|pair| pair[0].1 > pair[1].0) {
        return None;
    }

    let mut units = Vec::with_capacity(ranges.len() + 1);
    let mut remainder = String::with_capacity(body.len());
    let mut cursor = 0usize;
    for (start, end, symbol) in ranges {
        remainder.push_str(&body[cursor..start]);
        let definition = if internal_functions.contains(&symbol) {
            externalize_native_function_linkage(&body[start..end], &externalized_private)
        } else {
            body[start..end].to_string()
        };
        let mut unit = String::with_capacity(shared_prefix.len() + definition.len());
        unit.push_str(&shared_prefix);
        unit.push_str(&definition);
        units.push(unit);
        cursor = end;
    }
    remainder.push_str(&body[cursor..]);
    if !remainder.trim().is_empty() {
        let mut remainder_unit = String::with_capacity(shared_prefix.len() + remainder.len());
        remainder_unit.push_str(&shared_prefix);
        remainder_unit.push_str(&remainder);
        units.push(remainder_unit);
    }
    Some(units)
}

fn native_partition_symbols(source: &str) -> impl Iterator<Item = &str> {
    source
        .match_indices("flux__")
        .filter_map(|(offset, _)| native_partition_symbol_at_start(&source[offset..]))
}

fn externalize_native_function_linkage(source: &str, functions: &BTreeSet<String>) -> String {
    source
        .split_inclusive('\n')
        .map(|line| {
            if native_partition_symbol(line).is_some_and(|symbol| functions.contains(symbol)) {
                if line.trim_start().starts_with("static inline ") {
                    line.replacen("static inline ", "", 1)
                } else if line.trim_start().starts_with("static ") {
                    line.replacen("static ", "", 1)
                } else {
                    line.to_string()
                }
            } else {
                line.to_string()
            }
        })
        .collect()
}

fn native_flux_function_symbol(line: &str) -> Option<&str> {
    native_symbol_with_prefix(line, "flux__fn_")
}

fn native_function_helper_symbol(line: &str) -> Option<&str> {
    [
        "flux__lambda_",
        "flux__bind_",
        "flux__async_body_",
        "flux__async_start_",
        "flux__async_await_",
        "flux__async_finish_",
        "flux__async_release_",
        "flux__async_resume_",
        "flux__async_run_",
    ]
    .into_iter()
    .filter_map(|prefix| {
        line.find(prefix)
            .zip(native_symbol_with_prefix(line, prefix))
    })
    .min_by_key(|(start, _)| *start)
    .map(|(_, symbol)| symbol)
}

fn native_partition_symbol(line: &str) -> Option<&str> {
    [
        "flux__fn_",
        "flux__lambda_",
        "flux__bind_",
        "flux__async_body_",
        "flux__async_start_",
        "flux__async_await_",
        "flux__async_finish_",
        "flux__async_release_",
        "flux__async_resume_",
        "flux__async_run_",
    ]
    .into_iter()
    .filter_map(|prefix| {
        line.find(prefix)
            .zip(native_symbol_with_prefix(line, prefix))
    })
    .min_by_key(|(start, _)| *start)
    .map(|(_, symbol)| symbol)
}

fn native_partition_symbol_at_start(source: &str) -> Option<&str> {
    [
        "flux__fn_",
        "flux__lambda_",
        "flux__bind_",
        "flux__async_body_",
        "flux__async_start_",
        "flux__async_await_",
        "flux__async_finish_",
        "flux__async_release_",
        "flux__async_resume_",
        "flux__async_run_",
    ]
    .into_iter()
    .find_map(|prefix| {
        source
            .starts_with(prefix)
            .then(|| native_symbol_with_prefix(source, prefix))
            .flatten()
    })
}

fn native_symbol_with_prefix<'a>(line: &'a str, prefix: &str) -> Option<&'a str> {
    let start = line.find(prefix)?;
    let tail = &line[start..];
    let length = tail
        .bytes()
        .take_while(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
        .count();
    (length > prefix.len()).then_some(&tail[..length])
}

fn native_c_block_end(source: &str, open: usize) -> Option<usize> {
    let bytes = source.as_bytes();
    if bytes.get(open) != Some(&b'{') {
        return None;
    }
    let mut depth = 0usize;
    let mut quote = None::<u8>;
    let mut escaped = false;
    let mut line_comment = false;
    let mut block_comment = false;
    let mut cursor = open;
    while cursor < bytes.len() {
        let byte = bytes[cursor];
        if line_comment {
            if byte == b'\n' {
                line_comment = false;
            }
            cursor += 1;
            continue;
        }
        if block_comment {
            if byte == b'*' && bytes.get(cursor + 1) == Some(&b'/') {
                block_comment = false;
                cursor += 2;
            } else {
                cursor += 1;
            }
            continue;
        }
        if let Some(active_quote) = quote {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == active_quote {
                quote = None;
            }
            cursor += 1;
            continue;
        }
        if byte == b'/' && bytes.get(cursor + 1) == Some(&b'/') {
            line_comment = true;
            cursor += 2;
            continue;
        }
        if byte == b'/' && bytes.get(cursor + 1) == Some(&b'*') {
            block_comment = true;
            cursor += 2;
            continue;
        }
        if matches!(byte, b'\'' | b'"') {
            quote = Some(byte);
            cursor += 1;
            continue;
        }
        if byte == b'{' {
            depth += 1;
        } else if byte == b'}' {
            depth = depth.checked_sub(1)?;
            if depth == 0 {
                cursor += 1;
                if bytes.get(cursor) == Some(&b'\r') {
                    cursor += 1;
                }
                if bytes.get(cursor) == Some(&b'\n') {
                    cursor += 1;
                }
                return Some(cursor);
            }
        }
        cursor += 1;
    }
    None
}

fn native_source_line_path(line: &str) -> Option<&str> {
    let line = line.trim_start();
    if !line.starts_with("#line ") {
        return None;
    }
    let start = line.find('"')?;
    let end = line.rfind('"')?;
    (end > start).then_some(&line[start + 1..end])
}

fn native_partition_safety_line(line: &str, block_comment: &mut bool) -> String {
    let bytes = line.as_bytes();
    let mut sanitized = Vec::with_capacity(bytes.len());
    let mut quote = None::<u8>;
    let mut escaped = false;
    let mut cursor = 0usize;
    while cursor < bytes.len() {
        let byte = bytes[cursor];
        if *block_comment {
            sanitized.push(b' ');
            if byte == b'*' && bytes.get(cursor + 1) == Some(&b'/') {
                sanitized.push(b' ');
                *block_comment = false;
                cursor += 2;
            } else {
                cursor += 1;
            }
            continue;
        }
        if let Some(active_quote) = quote {
            sanitized.push(b' ');
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == active_quote {
                quote = None;
            }
            cursor += 1;
            continue;
        }
        if byte == b'/' && bytes.get(cursor + 1) == Some(&b'/') {
            sanitized.resize(bytes.len(), b' ');
            break;
        }
        if byte == b'/' && bytes.get(cursor + 1) == Some(&b'*') {
            sanitized.push(b' ');
            sanitized.push(b' ');
            *block_comment = true;
            cursor += 2;
            continue;
        }
        if matches!(byte, b'\'' | b'"') {
            sanitized.push(b' ');
            quote = Some(byte);
            cursor += 1;
            continue;
        }
        sanitized.push(byte);
        cursor += 1;
    }
    String::from_utf8(sanitized).expect("sanitized generated C remains UTF-8")
}

fn native_prefix_is_module_partition_safe(prefix: &str) -> bool {
    let mut depth = 0i32;
    let mut block_comment = false;
    for line in prefix.lines() {
        let sanitized = native_partition_safety_line(line, &mut block_comment);
        let trimmed = sanitized.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if depth > 0 && trimmed.starts_with("static ") {
            return false;
        }
        if let Some(open) = trimmed.find('{')
            && trimmed[open + 1..].contains("static ")
        {
            return false;
        }
        if depth == 0 && trimmed.starts_with("static ") {
            let header_end = ['=', '{', ';']
                .into_iter()
                .filter_map(|delimiter| trimmed.find(delimiter))
                .min()
                .unwrap_or(trimmed.len());
            if !trimmed[..header_end].contains('(') {
                return false;
            }
        }
        let declaration = trimmed.split('=').next().unwrap_or(trimmed);
        if depth == 0
            && trimmed.ends_with(';')
            && !declaration.contains('(')
            && !trimmed.starts_with("extern ")
            && !trimmed.starts_with("typedef ")
            && !trimmed.starts_with("struct ")
            && !trimmed.starts_with("enum ")
            && !trimmed.starts_with("union ")
            && !trimmed.starts_with("_Static_assert")
        {
            return false;
        }
        for ch in trimmed.chars() {
            match ch {
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth < 0 {
                        return false;
                    }
                }
                _ => {}
            }
        }
    }
    depth == 0 && !block_comment
}

fn build_native_configured(
    c_source: &str,
    output: &Path,
    mode: BuildMode,
    instrumentation: NativeInstrumentation,
    native_target: &NativeTargetOptions,
    native_package: Option<&fluxc::project::NativePackageConfig>,
    static_link: bool,
) -> Result<(), String> {
    if let Some(sysroot) = native_target.sysroot.as_deref()
        && !sysroot.is_dir()
    {
        return Err(format!(
            "native sysroot '{}' is not a directory",
            sysroot.display()
        ));
    }
    let gtk = c_source.contains("#include <gtk/gtk.h>");
    if static_link && gtk {
        return Err("static packaging supports headless programs only".to_string());
    }
    let gtk_cflags = if gtk {
        pkg_config_flags("--cflags", "gtk4")?
    } else {
        Vec::new()
    };
    let gtk_libs = if gtk {
        pkg_config_flags("--libs", "gtk4")?
    } else {
        Vec::new()
    };
    let sqlite = c_source.contains("#include <sqlite3.h>");
    let sqlite_cflags = if sqlite {
        pkg_config_flags("--cflags", "sqlite3")?
    } else {
        Vec::new()
    };
    let sqlite_libs = if sqlite {
        pkg_config_flags("--libs", "sqlite3")?
    } else {
        Vec::new()
    };
    let crypto = c_source.contains("#include <openssl/sha.h>");
    let crypto_cflags = if crypto {
        pkg_config_flags("--cflags", "openssl")?
    } else {
        Vec::new()
    };
    let crypto_libs = if crypto {
        pkg_config_flags("--libs", "openssl")?
    } else {
        Vec::new()
    };
    let libsecret = c_source.contains("#include <libsecret/secret.h>");
    let libsecret_cflags = if libsecret {
        pkg_config_flags("--cflags", "libsecret-1")?
    } else {
        Vec::new()
    };
    let libsecret_libs = if libsecret {
        pkg_config_flags("--libs", "libsecret-1")?
    } else {
        Vec::new()
    };
    let mut native_cflags = gtk_cflags;
    native_cflags.extend(sqlite_cflags);
    native_cflags.extend(crypto_cflags);
    native_cflags.extend(libsecret_cflags);
    let mut native_libs = gtk_libs;
    native_libs.extend(sqlite_libs);
    native_libs.extend(crypto_libs);
    native_libs.extend(libsecret_libs);
    if native_target.codegen_target() == fluxc::codegen::NativeTarget::Windows {
        native_libs.extend(
            windows_native_system_libraries(c_source)
                .into_iter()
                .map(str::to_string),
        );
    }
    if let Some(native_package) = native_package {
        native_libs.extend(
            native_package
                .search_paths
                .iter()
                .map(|path| format!("-L{}", path.display())),
        );
        native_libs.extend(
            native_package
                .libraries
                .iter()
                .map(|library| format!("-l{library}")),
        );
    }
    let cache_enabled = native_package.is_none_or(|native_package| {
        native_package.libraries.is_empty() && native_package.search_paths.is_empty()
    });
    let toolchain_identity =
        native_toolchain_cache_identity(gtk, sqlite, libsecret, native_target)?;
    let cache = native_build_cache_path_configured(
        c_source,
        mode,
        instrumentation,
        native_target,
        &toolchain_identity,
        &native_cflags,
        &native_libs,
        static_link,
    );
    if cache_enabled && cache.is_file() && native_cache_entry_is_valid(&cache) {
        install_native_artifact(&cache, output).map_err(|error| {
            format!(
                "failed to restore native build cache '{}' to '{}': {error}",
                cache.display(),
                output.display()
            )
        })?;
        return Ok(());
    }
    if cache_enabled && cache.exists() {
        let _ = fs::remove_file(&cache);
        let _ = fs::remove_file(native_cache_metadata_path(&cache));
    }

    let partitioned_units =
        if cache_enabled && native_target.codegen_target() == fluxc::codegen::NativeTarget::Linux {
            partition_native_c_by_source(c_source)
        } else {
            None
        };
    let unit_sources = partitioned_units
        .as_ref()
        .map(|units| units.iter().map(String::as_str).collect::<Vec<_>>())
        .unwrap_or_else(|| vec![c_source]);
    let mut objects = Vec::with_capacity(unit_sources.len());
    let mut temporary_objects = Vec::new();

    for unit_source in unit_sources {
        let object_cache = native_object_cache_path_configured(
            unit_source,
            mode,
            instrumentation,
            native_target,
            &toolchain_identity,
            &native_cflags,
        );
        let object_is_cached = object_cache.is_file() && native_cache_entry_is_valid(&object_cache);
        if !object_is_cached && object_cache.exists() {
            let _ = fs::remove_file(&object_cache);
            let _ = fs::remove_file(native_cache_metadata_path(&object_cache));
        }

        if object_is_cached
            && let Some(object) = stage_native_cached_object(&object_cache, output, unit_source)
        {
            temporary_objects.push(object.clone());
            objects.push(object);
            continue;
        }

        let object = native_temporary_object_path(output, unit_source);
        let _ = fs::remove_file(&object);
        let mut compile = Command::new("clang");
        compile
            .args(["-std=c17", "-fwrapv"])
            .args(mode.clang_args());
        if let Some(target) = native_target.triple.as_deref() {
            compile.arg(format!("--target={target}"));
        }
        if let Some(sysroot) = native_target.sysroot.as_deref() {
            compile.arg(format!("--sysroot={}", sysroot.display()));
        }
        match instrumentation {
            NativeInstrumentation::None => {}
            NativeInstrumentation::Gprof => {
                compile.arg("-pg");
            }
            NativeInstrumentation::Coverage => {
                compile.args(["-fprofile-instr-generate", "-fcoverage-mapping"]);
                compile.arg(format!(
                    "-fcoverage-compilation-dir={COVERAGE_COMPILATION_DIR}"
                ));
            }
            NativeInstrumentation::AddressSanitizer => {
                compile.arg("-fsanitize=address");
            }
            NativeInstrumentation::Timeline => {
                compile.arg("-DFLUX_PROFILE_TIMELINE=1");
            }
        }
        compile
            .args(&native_cflags)
            .args(["-x", "c", "-", "-c"])
            .arg("-o")
            .arg(&object);
        let mut child = compile
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| format!("failed to launch clang compiler: {error}"))?;
        child
            .stdin
            .take()
            .expect("clang compiler stdin was configured as piped")
            .write_all(unit_source.as_bytes())
            .map_err(|error| format!("failed to send generated C to clang compiler: {error}"))?;
        let compile_result = child
            .wait_with_output()
            .map_err(|error| format!("failed to wait for clang compiler: {error}"))?;
        if !compile_result.status.success() {
            let _ = fs::remove_file(&object);
            for temporary in &temporary_objects {
                let _ = fs::remove_file(temporary);
            }
            return Err(format!(
                "native backend compilation failed:\n{}",
                String::from_utf8_lossy(&compile_result.stderr)
            ));
        }

        if let Some(parent) = object_cache.parent()
            && fs::create_dir_all(parent).is_ok()
        {
            let temporary_cache =
                object_cache.with_extension(format!("o.tmp-{}", std::process::id()));
            if fs::copy(&object, &temporary_cache).is_ok() {
                if fs::rename(&temporary_cache, &object_cache).is_err() {
                    let _ = fs::remove_file(&temporary_cache);
                } else if write_native_cache_metadata(&object_cache).is_err() {
                    let _ = fs::remove_file(&object_cache);
                    let _ = fs::remove_file(native_cache_metadata_path(&object_cache));
                } else {
                    prune_native_cache_directory(
                        object_cache.parent(),
                        Some("o"),
                        &object_cache,
                        NATIVE_CACHE_RETAINED_ARTIFACTS,
                        NATIVE_CACHE_PRUNE_GRACE,
                    );
                }
            }
        }
        temporary_objects.push(object.clone());
        objects.push(object);
    }

    let mut link = Command::new("clang");
    link.args(native_clang_link_args(mode, native_target));
    if let Some(target) = native_target.triple.as_deref() {
        link.arg(format!("--target={target}"));
    }
    if let Some(sysroot) = native_target.sysroot.as_deref() {
        link.arg(format!("--sysroot={}", sysroot.display()));
    }
    if static_link {
        link.arg("-static");
    }
    match instrumentation {
        NativeInstrumentation::None | NativeInstrumentation::Timeline => {}
        NativeInstrumentation::Gprof => {
            link.arg("-pg");
        }
        NativeInstrumentation::Coverage => {
            link.arg("-fprofile-instr-generate");
        }
        NativeInstrumentation::AddressSanitizer => {
            link.arg("-fsanitize=address");
        }
    }
    link.args(&objects).args(&native_cflags).args(&native_libs);
    let temporary_output = native_temporary_artifact_path(output, c_source);
    link.arg("-o").arg(&temporary_output);
    let output_result = link.stdout(Stdio::piped()).stderr(Stdio::piped()).output();
    for object in &temporary_objects {
        let _ = fs::remove_file(object);
    }
    let output_result =
        output_result.map_err(|error| format!("failed to launch clang linker: {error}"))?;
    if !output_result.status.success() {
        let _ = fs::remove_file(&temporary_output);
        return Err(format!(
            "native backend link failed:\n{}",
            String::from_utf8_lossy(&output_result.stderr)
        ));
    }
    fs::rename(&temporary_output, output).map_err(|error| {
        let _ = fs::remove_file(&temporary_output);
        format!(
            "failed to publish native artifact '{}' to '{}': {error}",
            temporary_output.display(),
            output.display()
        )
    })?;
    if cache_enabled
        && let Some(parent) = cache.parent()
        && fs::create_dir_all(parent).is_ok()
    {
        let temporary_cache = cache.with_extension(format!("tmp-{}", std::process::id()));
        if fs::copy(output, &temporary_cache).is_ok() {
            if fs::rename(&temporary_cache, &cache).is_err() {
                let _ = fs::remove_file(&temporary_cache);
            } else if write_native_cache_metadata(&cache).is_err() {
                let _ = fs::remove_file(&cache);
                let _ = fs::remove_file(native_cache_metadata_path(&cache));
            } else {
                prune_native_cache_directory(
                    cache.parent(),
                    None,
                    &cache,
                    NATIVE_CACHE_RETAINED_ARTIFACTS,
                    NATIVE_CACHE_PRUNE_GRACE,
                );
            }
        }
    }
    Ok(())
}

fn native_temporary_artifact_path(output: &Path, c_source: &str) -> PathBuf {
    output.with_extension(format!(
        "tmp-build-{}-{:016x}",
        std::process::id(),
        reproducibility_hash(c_source.as_bytes())
    ))
}

fn native_temporary_object_path(output: &Path, c_source: &str) -> PathBuf {
    output.with_extension(format!(
        "tmp-object-{}-{:016x}",
        std::process::id(),
        reproducibility_hash(c_source.as_bytes())
    ))
}

fn stage_native_cached_object(cache: &Path, output: &Path, c_source: &str) -> Option<PathBuf> {
    let staged = native_temporary_object_path(output, c_source);
    let _ = fs::remove_file(&staged);
    if fs::copy(cache, &staged).is_ok() {
        Some(staged)
    } else {
        let _ = fs::remove_file(&staged);
        None
    }
}

fn install_native_artifact(source: &Path, output: &Path) -> std::io::Result<()> {
    let temporary = native_temporary_artifact_path(
        output,
        &format!("cache:{}:{}", source.display(), output.display()),
    );
    let result = (|| {
        fs::copy(source, &temporary)?;
        fs::rename(&temporary, output)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result.map(|_| ())
}

fn native_cache_metadata_path(cache: &Path) -> PathBuf {
    cache.with_extension("meta")
}

fn reproducibility_hash(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf29ce484222325u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn reproducibility_file_hash(path: &Path) -> Option<String> {
    fs::read(path)
        .ok()
        .map(|bytes| format!("{:016x}", reproducibility_hash(&bytes)))
}

fn metadata_value(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
}

fn write_reproducibility_metadata(
    output: &Path,
    artifact: &Path,
    target: &Path,
    generated: &str,
    mode: BuildMode,
    native_target: &NativeTargetOptions,
) -> Result<(), CliError> {
    let manifest_path = if target.is_dir() {
        Some(target.join("flux.toml"))
    } else if target.file_name().and_then(|name| name.to_str()) == Some("flux.toml") {
        Some(target.to_path_buf())
    } else {
        None
    };
    let manifest_hash = manifest_path
        .as_deref()
        .and_then(reproducibility_file_hash)
        .unwrap_or_else(|| "none".to_string());
    let lock_root = manifest_path
        .as_deref()
        .and_then(|_| fluxc::project::workspace_package_targets(target).ok())
        .and_then(|targets| targets.first().cloned())
        .and_then(|manifest| manifest.parent().map(Path::to_path_buf));
    let lock_hash = lock_root
        .or_else(|| {
            manifest_path
                .as_deref()
                .and_then(Path::parent)
                .map(Path::to_path_buf)
        })
        .map(|root| root.join("flux.lock"))
        .and_then(|path| reproducibility_file_hash(&path))
        .unwrap_or_else(|| "none".to_string());
    let gtk = generated.contains("#include <gtk/gtk.h>");
    let sqlite = generated.contains("#include <sqlite3.h>");
    let libsecret = generated.contains("#include <libsecret/secret.h>");
    let toolchain = native_toolchain_cache_identity(gtk, sqlite, libsecret, native_target)
        .map_err(CliError::Message)?;
    let sysroot_hash = native_sysroot_cache_identity(native_target.sysroot.as_deref());
    let mut metadata = String::new();
    metadata.push_str("format = \"flux-reproducibility-v1\"\n");
    metadata.push_str(&format!(
        "flux_version = \"{}\"\n",
        env!("CARGO_PKG_VERSION")
    ));
    metadata.push_str(&format!("mode = \"{}\"\n", mode.name()));
    metadata.push_str(&format!(
        "source_hash = \"{:016x}\"\n",
        reproducibility_hash(generated.as_bytes())
    ));
    let artifact_hash = reproducibility_file_hash(artifact).ok_or_else(|| {
        CliError::Message(format!(
            "failed to hash reproducibility artifact '{}'",
            artifact.display()
        ))
    })?;
    metadata.push_str(&format!("artifact_hash = \"{artifact_hash}\"\n"));
    metadata.push_str(&format!("manifest_hash = \"{manifest_hash}\"\n"));
    metadata.push_str(&format!("lock_hash = \"{lock_hash}\"\n"));
    metadata.push_str(&format!(
        "target = \"{}\"\n",
        metadata_value(native_target.triple.as_deref().unwrap_or("host"))
    ));
    metadata.push_str(&format!("sysroot_hash = \"{sysroot_hash}\"\n"));
    metadata.push_str(&format!("toolchain = \"{}\"\n", metadata_value(&toolchain)));
    metadata.push_str(&format!(
        "compiler_identity = \"{:016x}\"\n",
        reproducibility_hash(toolchain.as_bytes())
    ));
    metadata.push_str(&format!("sdk_identity = \"{sysroot_hash}\"\n"));
    metadata.push_str(&format!(
        "runtime_identity = \"{}-{}\"\n",
        env::consts::OS,
        env::consts::ARCH
    ));
    for key in ["SOURCE_DATE_EPOCH", "LC_ALL", "TZ"] {
        let value = env::var(key).unwrap_or_default();
        metadata.push_str(&format!("env_{key} = \"{}\"\n", metadata_value(&value)));
    }
    if let Some(parent) = output.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|error| {
            CliError::Message(format!(
                "failed to create reproducibility metadata directory '{}': {error}",
                parent.display()
            ))
        })?;
    }
    fs::write(output, metadata).map_err(|error| {
        CliError::Message(format!(
            "failed to write reproducibility metadata '{}': {error}",
            output.display()
        ))
    })?;
    Ok(())
}

fn parse_reproducibility_metadata(path: &Path) -> Result<BTreeMap<String, String>, CliError> {
    let source = fs::read_to_string(path).map_err(|error| {
        CliError::Message(format!(
            "failed to read reproducibility metadata '{}': {error}",
            path.display()
        ))
    })?;
    let mut fields = BTreeMap::new();
    for (index, raw_line) in source.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (key, raw_value) = line.split_once('=').ok_or_else(|| {
            CliError::Message(format!(
                "invalid reproducibility metadata line {} in '{}'",
                index + 1,
                path.display()
            ))
        })?;
        let key = key.trim();
        if key.is_empty()
            || !key
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        {
            return Err(CliError::Message(format!(
                "invalid reproducibility metadata key '{key}' in '{}'",
                path.display()
            )));
        }
        let raw_value = raw_value.trim();
        if raw_value.len() < 2 || !raw_value.starts_with('"') || !raw_value.ends_with('"') {
            return Err(CliError::Message(format!(
                "reproducibility metadata value for '{key}' must be quoted in '{}'",
                path.display()
            )));
        }
        let mut value = String::new();
        let mut chars = raw_value[1..raw_value.len() - 1].chars();
        while let Some(character) = chars.next() {
            if character != '\\' {
                value.push(character);
                continue;
            }
            value.push(match chars.next() {
                Some('n') => '\n',
                Some('r') => '\r',
                Some('\\') => '\\',
                Some(character) => {
                    return Err(CliError::Message(format!(
                        "unsupported escape '\\{character}' in reproducibility metadata '{}'",
                        path.display()
                    )));
                }
                None => {
                    return Err(CliError::Message(format!(
                        "unterminated escape in reproducibility metadata '{}'",
                        path.display()
                    )));
                }
            });
        }
        if fields.insert(key.to_string(), value).is_some() {
            return Err(CliError::Message(format!(
                "duplicate reproducibility metadata key '{key}' in '{}'",
                path.display()
            )));
        }
    }
    if fields.get("format").map(String::as_str) != Some("flux-reproducibility-v1") {
        return Err(CliError::Message(format!(
            "unsupported or missing reproducibility metadata format in '{}'",
            path.display()
        )));
    }
    Ok(fields)
}

fn verify_reproducibility_metadata(left: &Path, right: &Path) -> Result<(), CliError> {
    let left_fields = parse_reproducibility_metadata(left)?;
    let right_fields = parse_reproducibility_metadata(right)?;
    let mut mismatches = Vec::<String>::new();
    for key in left_fields.keys().chain(right_fields.keys()) {
        if left_fields.get(key) != right_fields.get(key) && !mismatches.contains(key) {
            mismatches.push(key.clone());
        }
    }
    if mismatches.is_empty() {
        println!("reproducibility verified: metadata and artifacts match");
        Ok(())
    } else {
        Err(CliError::Message(format!(
            "reproducibility mismatch for field(s): {}",
            mismatches.join(", ")
        )))
    }
}

fn native_cache_file_identity(path: &Path) -> io::Result<(u64, u64)> {
    let mut file = fs::File::open(path)?;
    let mut hash = 0xcbf29ce484222325u64;
    let mut size = 0u64;
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        size = size.saturating_add(read as u64);
        for byte in &buffer[..read] {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x100000001b3);
        }
    }
    Ok((size, hash))
}

fn native_cache_entry_is_valid(cache: &Path) -> bool {
    let Ok(metadata) = fs::read_to_string(native_cache_metadata_path(cache)) else {
        return false;
    };
    let mut fields = metadata.split_whitespace();
    let Some("v1") = fields.next() else {
        return false;
    };
    let Some(expected_size) = fields.next().and_then(|value| value.parse::<u64>().ok()) else {
        return false;
    };
    let Some(expected_hash) = fields
        .next()
        .and_then(|value| u64::from_str_radix(value, 16).ok())
    else {
        return false;
    };
    if fields.next().is_some() {
        return false;
    }
    matches!(
        native_cache_file_identity(cache),
        Ok((actual_size, actual_hash)) if actual_size == expected_size && actual_hash == expected_hash
    )
}

fn write_native_cache_metadata(cache: &Path) -> io::Result<()> {
    let (size, hash) = native_cache_file_identity(cache)?;
    let metadata = native_cache_metadata_path(cache);
    let temporary = metadata.with_extension(format!("meta.tmp-{}", std::process::id()));
    fs::write(&temporary, format!("v1 {size} {hash:016x}\n"))?;
    if let Err(error) = fs::rename(&temporary, &metadata) {
        let _ = fs::remove_file(&temporary);
        return Err(error);
    }
    Ok(())
}

fn native_toolchain_cache_identity(
    gtk: bool,
    sqlite: bool,
    libsecret: bool,
    native_target: &NativeTargetOptions,
) -> Result<String, String> {
    let clang = command_first_line("clang", &["--version"])?;
    let target_arg = native_target
        .triple
        .as_deref()
        .map(|target| format!("--target={target}"));
    let mut linker_args = Vec::new();
    if let Some(target_arg) = target_arg.as_deref() {
        linker_args.push(target_arg);
    }
    linker_args.push("-print-prog-name=ld");
    let linker = command_first_line("clang", &linker_args)?;
    let linker_version =
        command_first_line(&linker, &["--version"]).unwrap_or_else(|_| "unknown".to_string());
    let mut identity = format!("clang={clang}\nlinker={linker}\nlinkerVersion={linker_version}");
    if gtk {
        let gtk_version = command_first_line("pkg-config", &["--modversion", "gtk4"])?;
        identity.push_str(&format!("\ngtk4={gtk_version}"));
    }
    if sqlite {
        let sqlite_version = command_first_line("pkg-config", &["--modversion", "sqlite3"])?;
        identity.push_str(&format!("\nsqlite3={sqlite_version}"));
    }
    if libsecret {
        let libsecret_version = command_first_line("pkg-config", &["--modversion", "libsecret-1"])?;
        identity.push_str(&format!("\nlibsecret1={libsecret_version}"));
    }
    Ok(identity)
}

fn native_build_cache_path_configured(
    c_source: &str,
    mode: BuildMode,
    instrumentation: NativeInstrumentation,
    native_target: &NativeTargetOptions,
    toolchain_identity: &str,
    gtk_cflags: &[String],
    gtk_libs: &[String],
    static_link: bool,
) -> PathBuf {
    let target = native_target.triple.as_deref().unwrap_or("");
    let sysroot = native_sysroot_cache_identity(native_target.sysroot.as_deref());
    let mut hash = 0xcbf29ce484222325u64;
    for bytes in [
        b"flux-native-cache-v5".as_slice(),
        env!("CARGO_PKG_VERSION").as_bytes(),
        toolchain_identity.as_bytes(),
        gtk_cflags.join("\u{1f}").as_bytes(),
        gtk_libs.join("\u{1f}").as_bytes(),
        mode.name().as_bytes(),
        instrumentation.cache_tag().as_bytes(),
        env::consts::OS.as_bytes(),
        env::consts::ARCH.as_bytes(),
        target.as_bytes(),
        sysroot.as_bytes(),
        if static_link { b"static" } else { b"dynamic" },
        c_source.as_bytes(),
    ] {
        for byte in bytes {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x100000001b3);
        }
        hash ^= 0xff;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    native_build_cache_dir().join(format!("{hash:016x}"))
}

fn native_object_cache_path_configured(
    c_source: &str,
    mode: BuildMode,
    instrumentation: NativeInstrumentation,
    native_target: &NativeTargetOptions,
    toolchain_identity: &str,
    native_cflags: &[String],
) -> PathBuf {
    let target = native_target.triple.as_deref().unwrap_or("");
    let sysroot = native_sysroot_cache_identity(native_target.sysroot.as_deref());
    let mut hash = 0xcbf29ce484222325u64;
    for bytes in [
        b"flux-native-object-cache-v1".as_slice(),
        env!("CARGO_PKG_VERSION").as_bytes(),
        toolchain_identity.as_bytes(),
        native_cflags.join("\u{1f}").as_bytes(),
        mode.name().as_bytes(),
        instrumentation.cache_tag().as_bytes(),
        env::consts::OS.as_bytes(),
        env::consts::ARCH.as_bytes(),
        target.as_bytes(),
        sysroot.as_bytes(),
        c_source.as_bytes(),
    ] {
        for byte in bytes {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x100000001b3);
        }
        hash ^= 0xff;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    native_build_cache_dir()
        .join("objects")
        .join(format!("{hash:016x}.o"))
}

fn native_sysroot_cache_identity(sysroot: Option<&Path>) -> String {
    let Some(sysroot) = sysroot else {
        return "none".to_string();
    };
    // `/` is the host filesystem rather than a relocatable SDK/sysroot. Walking
    // it would traverse procfs and the user's entire machine, and the host
    // compiler identity already captures the supported native toolchain path.
    if sysroot == Path::new("/") {
        return "host-root".to_string();
    }
    let mut files = Vec::new();
    collect_sysroot_cache_entries(sysroot, sysroot, &mut files);
    files.sort_by(|left, right| left.0.cmp(&right.0));
    let mut hash = 0xcbf29ce484222325u64;
    for (relative, kind, content) in files {
        for bytes in [relative.as_bytes(), kind.as_bytes(), &content] {
            for byte in bytes {
                hash ^= u64::from(*byte);
                hash = hash.wrapping_mul(0x100000001b3);
            }
            hash ^= 0xff;
            hash = hash.wrapping_mul(0x100000001b3);
        }
    }
    format!("{hash:016x}")
}

fn collect_sysroot_cache_entries(
    root: &Path,
    directory: &Path,
    entries: &mut Vec<(String, String, Vec<u8>)>,
) {
    let Ok(read_dir) = fs::read_dir(directory) else {
        entries.push((
            directory
                .strip_prefix(root)
                .unwrap_or(directory)
                .to_string_lossy()
                .into_owned(),
            "unreadable".to_string(),
            Vec::new(),
        ));
        return;
    };
    for entry in read_dir.filter_map(Result::ok) {
        let path = entry.path();
        let relative = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .to_string_lossy()
            .into_owned();
        let Ok(file_type) = entry.file_type() else {
            entries.push((relative, "unknown".to_string(), Vec::new()));
            continue;
        };
        if file_type.is_dir() {
            entries.push((relative.clone(), "directory".to_string(), Vec::new()));
            collect_sysroot_cache_entries(root, &path, entries);
        } else if file_type.is_file() {
            entries.push((
                relative,
                "file".to_string(),
                fs::read(&path).unwrap_or_default(),
            ));
        } else if file_type.is_symlink() {
            entries.push((
                relative,
                "symlink".to_string(),
                fs::read_link(&path)
                    .map(|target| target.to_string_lossy().as_bytes().to_vec())
                    .unwrap_or_default(),
            ));
        }
    }
}

fn prune_native_cache_directory(
    directory: Option<&Path>,
    extension: Option<&str>,
    protected: &Path,
    retained: usize,
    grace: Duration,
) {
    let Some(directory) = directory else {
        return;
    };
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    let mut artifacts = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_file()
                && path.extension().and_then(|value| value.to_str()) == extension
                && path != protected
        })
        .filter_map(|path| {
            let modified = fs::metadata(&path)
                .and_then(|metadata| metadata.modified())
                .ok()?;
            Some((modified, path))
        })
        .collect::<Vec<_>>();
    let protected_counts =
        protected.is_file() && protected.extension().and_then(|value| value.to_str()) == extension;
    let mut remaining = artifacts
        .len()
        .saturating_add(usize::from(protected_counts));
    if remaining <= retained {
        return;
    }
    artifacts.sort_by(|(left_modified, left_path), (right_modified, right_path)| {
        left_modified
            .cmp(right_modified)
            .then_with(|| left_path.cmp(right_path))
    });
    let now = SystemTime::now();
    for (modified, path) in artifacts {
        if remaining <= retained {
            break;
        }
        if now.duration_since(modified).unwrap_or_default() < grace {
            continue;
        }
        let _ = fs::remove_file(native_cache_metadata_path(&path));
        if fs::remove_file(path).is_ok() {
            remaining = remaining.saturating_sub(1);
        }
    }
}

fn native_build_cache_dir() -> PathBuf {
    if let Some(path) = env::var_os("FLUX_CACHE_DIR") {
        return PathBuf::from(path).join("native");
    }
    if let Some(path) = env::var_os("XDG_CACHE_HOME") {
        return PathBuf::from(path).join("flux/native");
    }
    if let Some(home) = env::var_os("HOME") {
        return PathBuf::from(home).join(".cache/flux/native");
    }
    env::temp_dir().join("flux-cache/native")
}

fn pkg_config_flags(kind: &str, package: &str) -> Result<Vec<String>, String> {
    let output = Command::new("pkg-config")
        .args([kind, package])
        .output()
        .map_err(|error| format!("failed to launch pkg-config for {package}: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "native backend requires {package}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .split_whitespace()
        .map(str::to_string)
        .collect())
}

fn usage() -> String {
    let command = command_name();
    format!(
        "usage: {command} new <directory> | {command} lock <package-dir|flux.toml> | {command} tree <package-dir|flux.toml> | {command} why <package-dir|flux.toml> <dependency> | {command} check <file.flux|package-dir|flux.toml> [--json] [--locked] | {command} analyze <file.flux|package-dir|flux.toml> [--json] [--locked] | {command} grammar --version | {command} ui --version | {command} abi --version | {command} memory --version | {command} platforms --version|--json | {command} format <file.flux> [--check] | {command} format --version | {command} emit-c <file.flux|package-dir|flux.toml> [-o file.c] | {command} emit-llvm <file.flux|package-dir|flux.toml> [-o file.ll] | {command} emit-c-header <file.flux|package-dir|flux.toml> [-o file.h] | {command} emit-apple-bindings <package-dir|flux.toml> [-o directory] | {command} build <file.flux|package-dir|flux.toml> [-o binary] [--reproducibility metadata] [--mode debug|profile|release] [--target <clang-triple>] [--sysroot <directory>] [--locked] | {command} verify-reproducibility <metadata-a> <metadata-b> | {command} build android <package-dir|flux.toml> [-o artifact] [--mode debug|profile|release] [--abi arm64-v8a|x86_64|armeabi-v7a] [--format apk|aab] | {command} package <package-dir|flux.toml> [-o path] [--mode debug|profile|release] [--format directory|tar.gz|container|systemd|static|msix] [--target <clang-triple>] [--sysroot <directory>] [--certificate <publisher.pfx>] [--locked] | {command} publish package <package-dir|flux.toml> [--repo owner/name] [--registry owner/name] | {command} publish android <package-dir|flux.toml> [-o artifact.aab] [--json] | {command} publish windows <package-dir|flux.toml> --certificate <publisher.pfx> --publisher <identity> [-o artifact.msix] [--target <triple>] [--json] | {command} run <file.flux|package-dir|flux.toml> [--mode debug|profile|release] [--locked] | {command} run android <package-dir|flux.toml> [--mode debug|profile|release] [--abi arm64-v8a|x86_64|armeabi-v7a] [--device <adb-serial>|waydroid] | {command} test <test.flux|package-dir|flux.toml> [--mode debug|profile|release] [--coverage] [--deterministic-time] [--locked] | {command} debug <file.flux|package-dir|flux.toml> [--break <file:line|function>] [--run] | {command} profile <file.flux|package-dir|flux.toml> [--alloc|--leaks|--sample] | {command} symbolize <native-binary> <address> [address ...] | {command} symbols split <native-binary> [-o directory] | {command} devices | {command} doctor | {command} clean <file.flux|package-dir|flux.toml> | {command} lsp"
    )
    .replace(
        &format!("usage: {command} new <directory> | {command} lock"),
        &format!("usage: {command} new <directory> | {command} registry validate <index-directory> | {command} add <package-dir|flux.toml> <dependency> <requirement|--path path [--version requirement]|--git url --rev revision> | {command} remove <package-dir|flux.toml> <dependency> | {command} fetch <package-dir|flux.toml> [--offline] | {command} update <package-dir|flux.toml> | {command} outdated <package-dir|flux.toml> | {command} vendor <package-dir|flux.toml> [-o directory] [--offline] | {command} lock"),
    )
    .replace(
        &format!(" | {command} build android <package-dir|flux.toml>"),
        &format!(
        " | {command} build web <file.flux|package-dir|flux.toml> [-o directory] [--wasm never|auto|always] | {command} build android <package-dir|flux.toml>"
        ),
    )
    .replace(
        &format!(" | {command} run android <package-dir|flux.toml>"),
        &format!(
            " | {command} run web <file.flux|package-dir|flux.toml> [--host address] [--port number] | {command} run android <package-dir|flux.toml>"
        ),
    )
    .replace(
        "--format directory|tar.gz|container|systemd|msix",
        "--format directory|tar.gz|container|systemd|static|msix",
    )
    .replace(
        &format!(" | {command} clean <file.flux|package-dir|flux.toml>"),
        &format!(" | {command} cache path|prune|clean | {command} clean <file.flux|package-dir|flux.toml>"),
    )
    .replace(
        "[--alloc|--leaks|--sample]",
        "[--alloc|--leaks|--sample|--timeline|--inspect-ui|--overlay]",
    )
    .replace(
        "[--coverage] [--deterministic-time]",
        "[--coverage] [--deterministic-time] [--ui] [--accessibility]",
    )
    .replace(
        &format!(" | {command} publish android <package-dir|flux.toml>"),
        &format!(
            " | {command} package web <file.flux|package-dir|flux.toml> [-o directory] [--wasm never|auto|always] | {command} publish android <package-dir|flux.toml> | {command} publish windows <package-dir|flux.toml> --certificate <publisher.pfx> --publisher <identity> [-o artifact.msix] [--target <triple>] [--json]"
        ),
    )
    .replace(
        &format!(" | {command} devices"),
        &format!(
            " | {command} symbols obfuscate <native-binary> [-o binary] | {command} devices"
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::{
        AdbDevice, AnalysisOptions, AndroidAbi, AndroidArtifactKind, AndroidRunTarget, BuildMode,
        CliError, NativeInstrumentation, NativeTargetOptions, PackageFormat, ProfileKind,
        WebDevState, WindowsPublishOptions, analysis_options, android_abi_from_runtime,
        android_activity_java_source, android_background_runner_java_source, android_build_options,
        android_job_service_java_source, android_manifest_xml, android_native_link_args,
        android_publish_options, android_secure_storage_java_source,
        android_work_manager_worker_java_source, apple_module_map, apple_module_name,
        base64_encode, build_native_configured, build_native_instrumented, build_options,
        clean_target, compile_web_html, debug_options, demangle_profile_symbols,
        display_flux_symbol, emit_llvm_from_c, find_android_compile_jar, github_repository_parts,
        json_string, linux_desktop_entry, msix_block_map_xml, msix_content_types_xml,
        msix_manifest_xml, msix_version, native_build_cache_path_configured,
        native_cache_entry_is_valid, native_clang_link_args, native_object_cache_path_configured,
        native_package_config_for_target, output_with_timeout, package_artifact_name,
        package_options, parse_adb_devices, partition_native_c_by_source, profile_options,
        profile_report_addresses, prune_native_cache_directory, publish_registry_package_command,
        registry_publish_options, select_android_run_target, split_symbols_options,
        stage_android_package_assets, stage_native_cached_object, stage_package_assets,
        symbolize_options, test_options, validate_android_publish_manifest,
        validate_msix_certificate, validate_msix_publisher, waydroid_status_is_running,
        web_dev_options, web_dev_response, web_source_stamp, windows_native_system_libraries,
        windows_publish_options, write_development_ui_string_patch, write_native_cache_metadata,
    };
    use std::fs;

    static REGISTRY_PUBLISH_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn clean_target_removes_project_codegen_cache() {
        let root = std::env::temp_dir().join(format!(
            "flux-clean-cache-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir_all(root.join(".flux/cache")).expect("cache fixture should be writable");
        fs::create_dir_all(root.join(".flux/ir-cache"))
            .expect("typed IR cache fixture should be writable");
        fs::create_dir_all(root.join(".flux/analysis-cache"))
            .expect("analysis cache fixture should be writable");
        fs::write(root.join(".flux/cache/codegen-dead.c"), "stale")
            .expect("cache fixture should contain an artifact");
        fs::write(root.join(".flux/ir-cache/function-dead.manifest"), "stale")
            .expect("typed IR cache fixture should contain an artifact");
        fs::write(
            root.join(".flux/analysis-cache/analysis-v1.manifest"),
            "stale",
        )
        .expect("analysis cache fixture should contain an artifact");
        let entry = root.join("main.flux");
        fs::write(&entry, "fn main() -> i64 {\n    return 0\n}\n")
            .expect("source fixture should be writable");

        clean_target(&entry).expect("clean should remove project cache");

        assert!(!root.join(".flux/cache").exists());
        assert!(!root.join(".flux/ir-cache").exists());
        assert!(!root.join(".flux/analysis-cache").exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn build_rejects_output_that_overwrites_flux_source() {
        let root = std::env::temp_dir().join(format!(
            "flux-build-source-output-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir_all(&root).expect("build fixture should be writable");
        let entry = root.join("main.flux");
        let source = "fn main() -> i64 {
    return 0
}
";
        fs::write(&entry, source).expect("source fixture should be writable");

        let error = super::build_native_target(
            &entry,
            Some(entry.clone()),
            None,
            BuildMode::Debug,
            NativeTargetOptions::default(),
        )
        .expect_err("build output must not overwrite a Flux source file");

        let CliError::Message(message) = error else {
            panic!("source/output collision should produce a CLI message");
        };
        assert!(message.contains("refusing to overwrite Flux source"));
        assert_eq!(
            fs::read_to_string(&entry).expect("source fixture should remain readable"),
            source
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn llvm_emission_uses_clang_ir_backend() {
        let ir = emit_llvm_from_c("int main(void) { return 7; }\n")
            .expect("Clang should emit LLVM IR from generated C");
        assert!(ir.contains("target triple"));
        assert!(ir.contains("define"));
        assert!(ir.contains("@main"));
    }

    #[cfg(unix)]
    #[test]
    fn registry_publish_package_runs_release_and_registry_pr_flow_locally() {
        use std::os::unix::fs::PermissionsExt;

        let _guard = REGISTRY_PUBLISH_ENV_LOCK.lock().unwrap();
        let root = std::env::temp_dir().join(format!(
            "flux-registry-publish-e2e-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let package = root.join("package");
        let registry_seed = root.join("registry-seed");
        let registry_remote = root.join("registry.git");
        std::fs::create_dir_all(package.join("src")).unwrap();
        std::fs::create_dir_all(package.join("tests")).unwrap();
        std::fs::write(
            package.join("flux.toml"),
            "[package]\nname = \"demo\"\nversion = \"1.0.0\"\nentry = \"src/main.flux\"\n",
        )
        .unwrap();
        std::fs::write(package.join("src/main.flux"), "fn main() -> i64 { 0 }\n").unwrap();
        std::fs::write(
            package.join("tests/publish.flux"),
            "fn main() -> i64 { 0 }\n",
        )
        .unwrap();

        assert!(
            std::process::Command::new("git")
                .args(["init", "--bare"])
                .arg(&registry_remote)
                .status()
                .unwrap()
                .success()
        );
        assert!(
            std::process::Command::new("git")
                .args(["init", "-b", "main"])
                .arg(&registry_seed)
                .status()
                .unwrap()
                .success()
        );
        std::fs::write(registry_seed.join("README.md"), "# Flux registry\n").unwrap();
        for args in [
            vec!["add", "README.md"],
            vec![
                "-c",
                "user.name=Flux Test",
                "-c",
                "user.email=flux-test@example.invalid",
                "commit",
                "-m",
                "seed registry",
            ],
        ] {
            assert!(
                std::process::Command::new("git")
                    .args(args)
                    .current_dir(&registry_seed)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        assert!(
            std::process::Command::new("git")
                .args(["remote", "add", "origin"])
                .arg(&registry_remote)
                .current_dir(&registry_seed)
                .status()
                .unwrap()
                .success()
        );
        assert!(
            std::process::Command::new("git")
                .args(["push", "origin", "main"])
                .current_dir(&registry_seed)
                .status()
                .unwrap()
                .success()
        );

        let fake_gh = root.join("gh");
        std::fs::write(
            &fake_gh,
            r#"#!/bin/sh
if [ "$1 $2" = "auth status" ]; then exit 0; fi
if [ "$1 $2" = "api user" ]; then printf 'publisher\n'; exit 0; fi
if [ "$1 $2" = "release create" ]; then test -f "$4"; exit $?; fi
if [ "$1 $2" = "repo view" ]; then printf 'main\n'; exit 0; fi
if [ "$1 $2" = "repo clone" ]; then git clone --quiet --branch main "$FLUX_FAKE_REGISTRY_REMOTE" "$4"; exit $?; fi
if [ "$1 $2" = "pr create" ]; then printf 'https://example.invalid/registry/pull/1\n'; exit 0; fi
exit 2
"#,
        )
        .unwrap();
        let mut permissions = std::fs::metadata(&fake_gh).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&fake_gh, permissions).unwrap();

        unsafe {
            std::env::set_var("FLUX_GITHUB_CLI", &fake_gh);
            std::env::set_var("FLUX_FAKE_REGISTRY_REMOTE", &registry_remote);
        }
        let result = publish_registry_package_command(&[
            package.to_string_lossy().into_owned(),
            "--repo".to_string(),
            "publisher/demo".to_string(),
            "--registry".to_string(),
            "publisher/registry".to_string(),
        ]);
        unsafe {
            std::env::remove_var("FLUX_GITHUB_CLI");
            std::env::remove_var("FLUX_FAKE_REGISTRY_REMOTE");
        }
        result.unwrap();

        let refs = std::process::Command::new("git")
            .args(["--git-dir"])
            .arg(&registry_remote)
            .args([
                "for-each-ref",
                "--format=%(refname:short)",
                "refs/heads/flux-publish-*",
            ])
            .output()
            .unwrap();
        assert!(refs.status.success());
        let branch = String::from_utf8(refs.stdout)
            .unwrap()
            .lines()
            .find(|line| line.starts_with("flux-publish-demo-1.0.0-"))
            .unwrap()
            .to_string();
        let metadata = std::process::Command::new("git")
            .args(["--git-dir"])
            .arg(&registry_remote)
            .args(["show", &format!("{branch}:demo/1.0.0.toml")])
            .output()
            .unwrap();
        assert!(metadata.status.success());
        let metadata = String::from_utf8(metadata.stdout).unwrap();
        assert!(metadata.contains("package = \"demo\""));
        assert!(metadata.contains("owner = \"publisher\""));
        assert!(metadata.contains("yanked = false"));
        let owner = std::process::Command::new("git")
            .args(["--git-dir"])
            .arg(&registry_remote)
            .args(["show", &format!("{branch}:demo/owner.txt")])
            .output()
            .unwrap();
        assert_eq!(String::from_utf8(owner.stdout).unwrap(), "publisher\n");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn registry_publish_options_and_github_repository_names_are_strict() {
        assert_eq!(
            registry_publish_options(&[
                "demo".to_string(),
                "--repo".to_string(),
                "flux-lang/demo".to_string(),
                "--registry".to_string(),
                "flux-lang/registry".to_string(),
            ])
            .unwrap(),
            super::RegistryPublishOptions {
                target: std::path::PathBuf::from("demo"),
                repository: Some("flux-lang/demo".to_string()),
                registry_repository: Some("flux-lang/registry".to_string()),
            }
        );
        assert_eq!(
            github_repository_parts("flux-lang/demo").unwrap(),
            ("flux-lang", "demo")
        );
        assert!(github_repository_parts("https://github.com/flux-lang/demo").is_err());
        assert!(github_repository_parts("flux-lang/demo.git").is_err());
        assert!(registry_publish_options(&["demo".to_string(), "--repo".to_string()]).is_err());
        assert!(
            registry_publish_options(&[
                "demo".to_string(),
                "--registry".to_string(),
                "a/b".to_string(),
                "--registry".to_string(),
                "a/c".to_string(),
            ])
            .is_err()
        );
    }

    #[test]
    fn web_dev_options_are_local_by_default_and_validate_overrides() {
        assert_eq!(
            web_dev_options(&[]).expect("default web dev options should parse"),
            ("127.0.0.1".to_string(), 4173)
        );
        assert_eq!(
            web_dev_options(&[
                "--host".to_string(),
                "0.0.0.0".to_string(),
                "--port".to_string(),
                "8080".to_string(),
            ])
            .expect("web dev overrides should parse"),
            ("0.0.0.0".to_string(), 8080)
        );
        assert!(web_dev_options(&["--port".to_string(), "nope".to_string()]).is_err());
        assert!(web_dev_options(&["--unknown".to_string()]).is_err());
    }

    #[test]
    fn web_dev_response_rebuilds_after_source_changes_and_keeps_reload_out_of_production() {
        let root = std::env::temp_dir().join(format!(
            "flux-web-dev-{}-{}",
            std::process::id(),
            std::thread::current().name().unwrap_or("test")
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("web dev fixture directory should be writable");
        let source = root.join("main.flux");
        std::fs::write(
            &source,
            "view Demo {\n    grid columns: 1fr\n    grid rows: auto\n\n    Text label at 1,1\n        text: \"Before\"\n}\n\napp Demo(title: \"Dev\")\n",
        )
        .expect("initial web dev source should be writable");

        let html = compile_web_html(&source).expect("initial web dev source should compile");
        assert!(!html.contains("/__flux_version"));
        let stamp = web_source_stamp(&source).expect("initial web source stamp should be readable");
        let mut state = WebDevState {
            html,
            checked_stamp: stamp,
            version: 1,
        };
        let (status, content_type, body) =
            web_dev_response(&source, &mut state, "/").expect("web root should render");
        assert_eq!(status, 200);
        assert_eq!(content_type, "text/html; charset=utf-8");
        assert!(body.contains("fluxDevVersion=1"));
        assert!(body.contains("/__flux_version"));
        assert!(body.contains("Before"));

        std::fs::write(
            &source,
            "view Demo {\n    grid columns: 1fr\n    grid rows: auto\n\n    Text label at 1,1\n        text: \"After source save\"\n}\n\napp Demo(title: \"Dev\")\n",
        )
        .expect("updated web dev source should be writable");
        let changed_stamp =
            web_source_stamp(&source).expect("updated web source stamp should be readable");
        assert_ne!(
            changed_stamp, stamp,
            "source-content edits must invalidate the web dev build"
        );
        let (_, _, version) = web_dev_response(&source, &mut state, "/__flux_version")
            .expect("version endpoint should observe source changes");
        assert_eq!(version, "2");
        let (_, _, rebuilt) = web_dev_response(&source, &mut state, "/index.html")
            .expect("rebuilt page should render");
        assert!(rebuilt.contains("After source save"));
        assert!(rebuilt.contains("fluxDevVersion=2"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn analysis_options_accept_json_and_locked_in_any_order() {
        let options = analysis_options("check", &["--locked".to_string(), "--json".to_string()])
            .expect("analysis options should parse");
        assert!(options.json);
        assert!(options.locked);
        assert_eq!(
            analysis_options("analyze", &[]).expect("analysis defaults should parse"),
            AnalysisOptions {
                json: false,
                locked: false,
            }
        );
        assert!(
            analysis_options("check", &["--locked".to_string(), "--locked".to_string()]).is_err()
        );
    }

    #[test]
    fn test_options_accept_coverage_without_confusing_build_output() {
        let options = test_options(&[
            "--coverage".to_string(),
            "--mode".to_string(),
            "profile".to_string(),
        ])
        .expect("test options should parse");
        assert!(options.coverage);
        assert_eq!(options.mode, BuildMode::Profile);
        assert!(!options.deterministic_time);
        assert!(!options.ui);
        assert!(!options.accessibility);
        assert!(!options.locked);
        let locked = test_options(&["--locked".to_string()]).expect("locked tests should parse");
        assert!(locked.locked);
        assert!(test_options(&["--locked".to_string(), "--locked".to_string()]).is_err());
        let deterministic = test_options(&["--deterministic-time".to_string()])
            .expect("deterministic test time should parse");
        assert!(deterministic.deterministic_time);
        let ui = test_options(&["--ui".to_string()]).expect("UI test mode should parse");
        assert!(ui.ui);
        assert!(!ui.accessibility);
        let accessibility = test_options(&["--accessibility".to_string()])
            .expect("accessibility test mode should parse");
        assert!(accessibility.ui);
        assert!(accessibility.accessibility);
        assert!(
            test_options(&["--accessibility".to_string(), "--ui".to_string()]).is_ok(),
            "explicit UI after implied UI should remain valid"
        );
        assert!(test_options(&["-o".to_string(), "test-bin".to_string()]).is_err());
        assert!(test_options(&["--coverage".to_string(), "--coverage".to_string()]).is_err());
        assert!(
            test_options(&[
                "--deterministic-time".to_string(),
                "--deterministic-time".to_string(),
            ])
            .is_err()
        );
        assert!(test_options(&["--ui".to_string(), "--ui".to_string()]).is_err());
        assert!(
            test_options(&["--accessibility".to_string(), "--accessibility".to_string(),]).is_err()
        );
    }

    #[test]
    fn profile_options_default_to_cpu_and_accept_specialized_modes() {
        let cpu = profile_options(&["app.flux".to_string()]).expect("CPU profile should parse");
        assert_eq!(cpu.kind, ProfileKind::Cpu);
        assert_eq!(cpu.target, std::path::Path::new("app.flux"));

        let allocation = profile_options(&["app.flux".to_string(), "--alloc".to_string()])
            .expect("allocation profile should parse");
        assert_eq!(allocation.kind, ProfileKind::Allocation);

        let leaks = profile_options(&["app.flux".to_string(), "--leaks".to_string()])
            .expect("leak profile should parse");
        assert_eq!(leaks.kind, ProfileKind::Leaks);

        let sampling = profile_options(&["app.flux".to_string(), "--sample".to_string()])
            .expect("sampling profile should parse");
        assert_eq!(sampling.kind, ProfileKind::Sampling);

        let timeline = profile_options(&["app.flux".to_string(), "--timeline".to_string()])
            .expect("timeline profile should parse");
        assert_eq!(timeline.kind, ProfileKind::Timeline);

        let inspector = profile_options(&["app.flux".to_string(), "--inspect-ui".to_string()])
            .expect("UI inspector profile should parse");
        assert_eq!(inspector.kind, ProfileKind::UiInspector);

        let overlay = profile_options(&["app.flux".to_string(), "--overlay".to_string()])
            .expect("performance overlay profile should parse");
        assert_eq!(overlay.kind, ProfileKind::PerformanceOverlay);
        assert!(profile_options(&["--alloc".to_string()]).is_err());
        assert!(
            profile_options(&[
                "app.flux".to_string(),
                "--alloc".to_string(),
                "--alloc".to_string(),
            ])
            .is_err()
        );
        assert!(
            profile_options(&[
                "app.flux".to_string(),
                "--alloc".to_string(),
                "--leaks".to_string(),
            ])
            .is_err()
        );
        assert!(
            profile_options(&[
                "app.flux".to_string(),
                "--sample".to_string(),
                "--leaks".to_string(),
            ])
            .is_err()
        );
        assert!(
            profile_options(&[
                "app.flux".to_string(),
                "--timeline".to_string(),
                "--alloc".to_string(),
            ])
            .is_err()
        );
        assert!(profile_options(&["app.flux".to_string(), "--heap".to_string()]).is_err());
    }

    #[test]
    fn performance_overlay_summary_aggregates_frame_and_layout_spans() {
        let report = concat!(
            "100\tframe\tui-refresh\tbegin\t0\n",
            "110\tlayout\tui-refresh\tbegin\t0\n",
            "160\tlayout\tui-refresh\tend\t0\n",
            "180\tframe\tui-refresh\tend\t0\n",
            "200\tframe\trequest\tbegin\t0\n",
            "240\tframe\trequest\tend\t0\n",
        );
        let summary = super::performance_overlay_summary(report);
        assert!(summary.contains("frame\tcount=2\tavg_us=60\tmax_us=80"));
        assert!(summary.contains("layout\tcount=1\tavg_us=50\tmax_us=50"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn timeline_instrumentation_defines_native_trace_macro() {
        let binary = std::env::temp_dir().join(format!(
            "flux-timeline-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system clock should be after the Unix epoch")
                .as_nanos()
        ));
        let source = "#ifndef FLUX_PROFILE_TIMELINE\n#error timeline instrumentation macro missing\n#endif\nint main(void) { return 0; }\n";
        build_native_instrumented(
            source,
            &binary,
            BuildMode::Profile,
            NativeInstrumentation::Timeline,
            None,
        )
        .expect("timeline profile binary should build");
        // Some overlay/filesystem combinations briefly keep a newly renamed
        // executable busy. Retry the launch so this regression test validates
        // the instrumentation macro rather than publication timing.
        let status = (0..5)
            .find_map(|_| match std::process::Command::new(&binary).status() {
                Ok(status) => Some(status),
                Err(error) if error.raw_os_error() == Some(26) => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                    None
                }
                Err(error) => panic!("timeline profile binary should run: {error}"),
            })
            .expect("timeline profile binary should become runnable");
        let _ = std::fs::remove_file(&binary);
        assert!(status.success());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn performance_overlay_timeline_builds_real_gtk_application() {
        let binary =
            std::env::temp_dir().join(format!("flux-overlay-gtk-test-{}", std::process::id()));
        let source = r#"
view OverlayDemo {
    grid columns: 1fr
    grid rows: auto
    Text title at 1,1
        text: "Overlay"
}
app OverlayDemo(title: "Overlay")
"#;
        let generated = crate::compile_to_c(source).expect("overlay app should generate native C");
        build_native_instrumented(
            &generated,
            &binary,
            BuildMode::Profile,
            NativeInstrumentation::Timeline,
            None,
        )
        .expect("timeline-instrumented GTK overlay app should build");
        assert!(binary.is_file());
        let _ = std::fs::remove_file(&binary);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn address_sanitizer_instrumentation_reports_native_leaks() {
        let binary = std::env::temp_dir().join(format!("flux-asan-test-{}", std::process::id()));
        let source = "#include <stdlib.h>\n#line 12 \"leak_test.flux\"\nint main(void) { void *p = malloc(32); ((volatile char *)p)[0] = 1; return p == 0; }\n";
        build_native_instrumented(
            source,
            &binary,
            BuildMode::Profile,
            NativeInstrumentation::AddressSanitizer,
            None,
        )
        .expect("AddressSanitizer profile binary should build");
        // Some overlay/filesystem combinations briefly keep a newly renamed
        // executable busy. Retrying the launch makes this regression test
        // validate ASan rather than that publication race.
        let output = (0..5)
            .find_map(|_| {
                match std::process::Command::new(&binary)
                    .env(
                        "ASAN_OPTIONS",
                        "detect_leaks=1:exitcode=86:symbolize=0:abort_on_error=0",
                    )
                    .output()
                {
                    Ok(output) => Some(output),
                    Err(error) if error.raw_os_error() == Some(26) => {
                        std::thread::sleep(std::time::Duration::from_millis(10));
                        None
                    }
                    Err(error) => panic!("AddressSanitizer profile binary should run: {error}"),
                }
            })
            .expect("AddressSanitizer profile binary should become runnable");
        let _ = std::fs::remove_file(&binary);
        assert_eq!(output.status.code(), Some(86));
        let stderr = String::from_utf8_lossy(&output.stderr);
        // The managed Linux runner may execute children under ptrace, which
        // LeakSanitizer explicitly does not support. Keep strict leak checks
        // when LSan is operational, but avoid treating that host limitation
        // as a compiler regression.
        if stderr.contains("LeakSanitizer has encountered a fatal error")
            && stderr.contains("does not work under ptrace")
        {
            return;
        }
        assert!(stderr.contains("LeakSanitizer: detected memory leaks"));
        assert!(stderr.contains("32 byte(s) leaked"));
    }

    #[test]
    fn profiler_extracts_addresses_and_demangles_flux_functions() {
        let report = " 50.0  0.01  0.01  1  10  10 flux__fn_sumRange (<stdin>:4 @ 12af)\n 50.0 0.02 0.01 main (<stdin>:9 @ 13B0)\n";
        assert_eq!(
            profile_report_addresses(report),
            ["12af".to_string(), "13B0".to_string()]
        );
        let demangled = demangle_profile_symbols(report);
        assert!(demangled.contains("sumRange (<stdin>:4 @ 12af)"));
        assert!(!demangled.contains("flux__fn_sumRange"));
    }

    #[test]
    fn symbol_tools_parse_addresses_outputs_and_flux_names() {
        let symbolize = symbolize_options(&[
            "app".to_string(),
            "0x401ABC".to_string(),
            "deadbeef".to_string(),
        ])
        .expect("symbolize options should parse");
        assert_eq!(symbolize.binary, std::path::Path::new("app"));
        assert_eq!(symbolize.addresses, ["401abc", "deadbeef"]);
        assert!(symbolize_options(&["app".to_string(), "xyz".to_string()]).is_err());
        assert_eq!(display_flux_symbol("flux__fn_calculate"), "calculate");
        assert_eq!(display_flux_symbol("main"), "main");

        let split =
            split_symbols_options(&["app".to_string(), "-o".to_string(), "symbols".to_string()])
                .expect("symbols split options should parse");
        assert_eq!(split.binary, std::path::Path::new("app"));
        assert_eq!(
            split.output_directory.as_deref(),
            Some(std::path::Path::new("symbols"))
        );
        assert!(split_symbols_options(&["app".to_string(), "--bad".to_string()]).is_err());
    }

    #[test]
    fn web_build_options_support_explicit_wasm_policy() {
        let defaults = super::web_build_options(&[]).expect("web defaults should parse");
        assert!(defaults.0.is_none());
        assert_eq!(defaults.1, crate::web::WasmPolicy::Never);

        let automatic = super::web_build_options(&[
            "--wasm".to_string(),
            "auto".to_string(),
            "-o".to_string(),
            "dist".to_string(),
        ])
        .expect("automatic WASM options should parse");
        assert_eq!(automatic.0.as_deref(), Some(std::path::Path::new("dist")));
        assert_eq!(automatic.1, crate::web::WasmPolicy::Auto);

        let forced = super::web_build_options(&["--wasm".to_string(), "always".to_string()])
            .expect("forced WASM options should parse");
        assert_eq!(forced.1, crate::web::WasmPolicy::Always);
        assert!(
            super::web_build_options(&["--wasm".to_string(), "sometimes".to_string()]).is_err()
        );
    }

    #[test]
    fn apple_bindings_use_a_stable_clang_module_surface() {
        assert_eq!(apple_module_name("demo-app"), "Flux_demo_app");
        assert_eq!(apple_module_name("123.demo"), "Flux_123_demo");
        assert_eq!(
            apple_module_map("Flux_demo_app"),
            "module Flux_demo_app {\n    header \"Flux_demo_app.h\"\n    export *\n}\n"
        );

        let root =
            std::env::temp_dir().join(format!("flux-apple-bindings-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("Apple binding test directory should be writable");
        let module = "Flux_demo";
        let header = crate::compile_to_c_header(
            "pub fn answer(value: i64) -> i64 {\n    return value\n}\nfn main() -> i64 {\n    return answer(0)\n}\n",
        )
        .expect("ABI-safe Flux source should emit a header");
        std::fs::write(root.join(format!("{module}.h")), header)
            .expect("Apple binding header should be writable");
        std::fs::write(root.join("module.modulemap"), apple_module_map(module))
            .expect("Apple module map should be writable");
        std::fs::write(
            root.join("consumer.m"),
            format!("@import {module};\nint main(void) {{ return 0; }}\n"),
        )
        .expect("Objective-C consumer should be writable");
        let objective_c_status = std::process::Command::new("clang")
            .args(["-fmodules", "-fsyntax-only", "-x", "objective-c"])
            .arg(format!(
                "-fmodules-cache-path={}",
                root.join("modules").display()
            ))
            .arg("-I")
            .arg(&root)
            .arg(root.join("consumer.m"))
            .status()
            .expect("clang should validate generated Apple bindings");
        assert!(
            objective_c_status.success(),
            "generated Clang module should import from Objective-C"
        );

        let swiftc_available = std::process::Command::new("swiftc")
            .arg("--version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success());
        if swiftc_available {
            std::fs::write(
                root.join("consumer.swift"),
                format!("import {module}\nfunc useFluxModule() -> Int64 {{ 42 }}\n"),
            )
            .expect("Swift consumer should be writable");
            let swift_status = std::process::Command::new("swiftc")
                .args(["-typecheck", "-I"])
                .arg(&root)
                .arg(root.join("consumer.swift"))
                .status()
                .expect("available swiftc should validate generated Apple bindings");
            assert!(
                swift_status.success(),
                "generated Clang module should import from Swift without a bridging header"
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn package_options_support_directory_archive_and_native_target_options() {
        let defaults = package_options(&[]).expect("default package options should parse");
        assert_eq!(defaults.mode, BuildMode::Release);
        assert_eq!(defaults.format, PackageFormat::Directory);
        assert!(defaults.output.is_none());
        assert_eq!(defaults.native_target, NativeTargetOptions::default());
        assert!(defaults.msix_certificate.is_none());
        assert!(defaults.msix_publisher.is_none());
        assert!(!defaults.locked);
        let locked = package_options(&["--locked".to_string()])
            .expect("locked package options should parse");
        assert!(locked.locked);
        assert!(package_options(&["--locked".to_string(), "--locked".to_string()]).is_err());

        let archive = package_options(&[
            "--format".to_string(),
            "tar.gz".to_string(),
            "--mode".to_string(),
            "profile".to_string(),
            "-o".to_string(),
            "app.tar.gz".to_string(),
            "--target".to_string(),
            "aarch64-unknown-linux-gnu".to_string(),
            "--sysroot".to_string(),
            "/opt/aarch64-sysroot".to_string(),
        ])
        .expect("archive package options should parse");
        assert_eq!(archive.mode, BuildMode::Profile);
        assert_eq!(archive.format, PackageFormat::TarGz);
        assert_eq!(
            archive.output.as_deref(),
            Some(std::path::Path::new("app.tar.gz"))
        );
        assert_eq!(
            archive.native_target.triple.as_deref(),
            Some("aarch64-unknown-linux-gnu")
        );
        assert_eq!(
            archive.native_target.sysroot.as_deref(),
            Some(std::path::Path::new("/opt/aarch64-sysroot"))
        );
        let container = package_options(&["--format".to_string(), "container".to_string()])
            .expect("container package options should parse");
        assert_eq!(container.format, PackageFormat::Container);
        let systemd = package_options(&["--format".to_string(), "systemd".to_string()])
            .expect("systemd package options should parse");
        assert_eq!(systemd.format, PackageFormat::Systemd);
        let static_package = package_options(&["--format".to_string(), "static".to_string()])
            .expect("static package options should parse");
        assert_eq!(static_package.format, PackageFormat::Static);
        let msix = package_options(&["--format".to_string(), "msix".to_string()])
            .expect("MSIX package options should parse");
        assert_eq!(msix.format, PackageFormat::Msix);
        let signed_msix = package_options(&[
            "--format".to_string(),
            "msix".to_string(),
            "--certificate".to_string(),
            "publisher.pfx".to_string(),
            "--publisher".to_string(),
            "CN=Flux Demo".to_string(),
        ])
        .expect("signed MSIX package options should parse");
        assert_eq!(
            signed_msix.msix_certificate.as_deref(),
            Some(std::path::Path::new("publisher.pfx"))
        );
        assert!(
            package_options(&[
                "--format".to_string(),
                "msix".to_string(),
                "--certificate".to_string(),
                "publisher.p12".to_string(),
            ])
            .is_err()
        );
        assert!(package_options(&["--format".to_string(), "zip".to_string()]).is_err());
        assert!(package_options(&["--target".to_string(), "not a triple".to_string()]).is_err());
    }

    #[test]
    fn msix_manifest_is_versioned_and_declares_full_trust_entrypoint() {
        let manifest = crate::project::PackageManifest {
            linux: crate::project::LinuxPackageConfig::default(),
            format_version: crate::project::PACKAGE_FORMAT_VERSION,
            name: "flux-demo".to_string(),
            version: Some("1.2.3".to_string()),
            entry: std::path::PathBuf::from("src/main.flux"),
            path: std::path::PathBuf::from("/tmp/flux-demo/flux.toml"),
            assets: None,
            dependencies: std::collections::BTreeMap::new(),
            constants: std::collections::BTreeMap::new(),
            translations: std::collections::BTreeMap::new(),
            native: crate::project::NativePackageConfig::default(),
            platform: crate::project::PlatformPackageConfig::default(),
            android: crate::project::AndroidPackageConfig {
                application_id: "app.flux.demo".to_string(),
                version_code: 1,
                min_sdk: 23,
                target_sdk: 36,
                permissions: Vec::new(),
                deep_links: Vec::new(),
                keystore: None,
                key_alias: None,
            },
            workspace_members: Vec::new(),
        };
        let xml = msix_manifest_xml(&manifest, "flux-demo.exe", Some("CN=Flux Demo"))
            .expect("MSIX manifest should emit");
        assert!(xml.contains("Name=\"flux-demo\""));
        assert!(xml.contains("Version=\"1.2.3.0\""));
        assert!(xml.contains("Publisher=\"CN=Flux Demo\""));
        assert!(xml.contains("Executable=\"flux-demo.exe\""));
        assert!(xml.contains("TargetDeviceFamily Name=\"Windows.Desktop\""));
        assert!(xml.contains("EntryPoint=\"Windows.FullTrustApplication\""));
        assert!(xml.contains(
            "xmlns:rescap=\"http://schemas.microsoft.com/appx/manifest/foundation/windows10/restrictedcapabilities\""
        ));
        assert!(xml.contains("IgnorableNamespaces=\"uap rescap\""));
        assert!(xml.contains("BackgroundColor=\"transparent\""));
        assert!(xml.contains("runFullTrust"));
        assert!(msix_version(&manifest).is_ok());
    }

    #[test]
    fn msix_publisher_identity_is_certificate_subject_shaped_and_safe() {
        assert!(validate_msix_publisher("CN=Flux Demo").is_ok());
        for invalid in ["", "Flux Demo", "CN=", " CN=Flux Demo", "CN=Flux Demo "] {
            assert!(
                validate_msix_publisher(invalid).is_err(),
                "publisher identity should be rejected: {invalid:?}"
            );
        }
        assert!(validate_msix_publisher("CN=Flux\nDemo").is_err());
    }

    #[test]
    fn msix_certificate_input_must_be_non_empty_regular_file() {
        let root =
            std::env::temp_dir().join(format!("flux-msix-certificate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("certificate test directory should be writable");
        let missing = root.join("missing.pfx");
        assert!(validate_msix_certificate(&missing).is_err());

        let directory = root.join("certificate-directory");
        std::fs::create_dir(&directory).expect("certificate directory should be creatable");
        assert!(validate_msix_certificate(&directory).is_err());

        let empty = root.join("empty.pfx");
        std::fs::write(&empty, []).expect("empty certificate should be writable");
        assert!(validate_msix_certificate(&empty).is_err());

        let certificate = root.join("publisher.pfx");
        std::fs::write(&certificate, [0x30, 0x82, 0x01, 0x00])
            .expect("certificate fixture should be writable");
        assert!(validate_msix_certificate(&certificate).is_ok());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn msix_metadata_contains_content_types_and_sha256_block_map() {
        let root = std::env::temp_dir().join(format!("flux-msix-metadata-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("Assets")).expect("MSIX fixture directory should be writable");
        fs::write(root.join("AppxManifest.xml"), b"manifest")
            .expect("manifest fixture should write");
        fs::write(root.join("Assets/icon.png"), b"png").expect("asset fixture should write");
        fs::write(root.join("[Content_Types].xml"), b"content types")
            .expect("content types fixture should write");

        assert_eq!(base64_encode(b"Man"), "TWFu");
        assert_eq!(base64_encode(b"Ma"), "TWE=");
        assert_eq!(base64_encode(b"M"), "TQ==");
        let content_types = msix_content_types_xml();
        assert!(content_types.contains("Extension=\"xml\""));
        assert!(content_types.contains("Extension=\"toml\""));
        assert!(content_types.contains("application/vnd.ms-appx.manifest+xml"));
        assert!(content_types.contains("application/vnd.ms-appx.blockmap+xml"));
        let block_map = msix_block_map_xml(&root).expect("block map should generate");
        assert!(block_map.contains("Name=\"AppxManifest.xml\" Size=\"8\" LfhSize=\"46\""));
        assert!(block_map.contains("Name=\"Assets\\icon.png\" Size=\"3\" LfhSize=\"45\""));
        assert!(!block_map.contains("[Content_Types].xml"));
        assert!(block_map.contains("Hash=\""));
        assert!(!block_map.contains("5d41402abc4b2a76b9719d911017c592"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn native_build_cache_separates_instrumentation_target_and_toolchain_configuration() {
        let source = "int main(void) { return 0; }";
        let toolchain = "clang=clang version test";
        let plain = native_build_cache_path_configured(
            source,
            BuildMode::Profile,
            NativeInstrumentation::None,
            &NativeTargetOptions::default(),
            toolchain,
            &[],
            &[],
            false,
        );
        let static_linked = native_build_cache_path_configured(
            source,
            BuildMode::Profile,
            NativeInstrumentation::None,
            &NativeTargetOptions::default(),
            toolchain,
            &[],
            &[],
            true,
        );
        let instrumented = native_build_cache_path_configured(
            source,
            BuildMode::Profile,
            NativeInstrumentation::Gprof,
            &NativeTargetOptions::default(),
            toolchain,
            &[],
            &[],
            false,
        );
        let targeted = native_build_cache_path_configured(
            source,
            BuildMode::Profile,
            NativeInstrumentation::None,
            &NativeTargetOptions {
                triple: Some("aarch64-unknown-linux-gnu".to_string()),
                sysroot: None,
            },
            toolchain,
            &[],
            &[],
            false,
        );
        let sysrooted = native_build_cache_path_configured(
            source,
            BuildMode::Profile,
            NativeInstrumentation::None,
            &NativeTargetOptions {
                triple: None,
                sysroot: Some(std::path::PathBuf::from("/opt/sysroot")),
            },
            toolchain,
            &[],
            &[],
            false,
        );
        let different_clang = native_build_cache_path_configured(
            source,
            BuildMode::Profile,
            NativeInstrumentation::None,
            &NativeTargetOptions::default(),
            "clang=clang version newer",
            &[],
            &[],
            false,
        );
        let different_gtk = native_build_cache_path_configured(
            source,
            BuildMode::Profile,
            NativeInstrumentation::None,
            &NativeTargetOptions::default(),
            toolchain,
            &["-I/opt/gtk/include".to_string()],
            &["-lgtk-4".to_string()],
            false,
        );
        assert_ne!(plain, static_linked);
        assert_ne!(plain, instrumented);
        assert_ne!(plain, targeted);
        assert_ne!(plain, sysrooted);
        assert_ne!(plain, different_clang);
        assert_ne!(plain, different_gtk);

        let object = native_object_cache_path_configured(
            source,
            BuildMode::Profile,
            NativeInstrumentation::None,
            &NativeTargetOptions::default(),
            toolchain,
            &[],
        );
        let object_instrumented = native_object_cache_path_configured(
            source,
            BuildMode::Profile,
            NativeInstrumentation::Gprof,
            &NativeTargetOptions::default(),
            toolchain,
            &[],
        );
        let object_targeted = native_object_cache_path_configured(
            source,
            BuildMode::Profile,
            NativeInstrumentation::None,
            &NativeTargetOptions {
                triple: Some("aarch64-unknown-linux-gnu".to_string()),
                sysroot: None,
            },
            toolchain,
            &[],
        );
        let object_different_clang = native_object_cache_path_configured(
            source,
            BuildMode::Profile,
            NativeInstrumentation::None,
            &NativeTargetOptions::default(),
            "clang=clang version newer",
            &[],
        );
        let object_different_cflags = native_object_cache_path_configured(
            source,
            BuildMode::Profile,
            NativeInstrumentation::None,
            &NativeTargetOptions::default(),
            toolchain,
            &["-I/opt/gtk/include".to_string()],
        );
        assert_ne!(object, object_instrumented);
        assert_ne!(object, object_targeted);
        assert_ne!(object, object_different_clang);
        assert_ne!(object, object_different_cflags);
        assert_eq!(
            object
                .parent()
                .and_then(|path| path.file_name())
                .and_then(|name| name.to_str()),
            Some("objects")
        );
    }

    #[test]
    fn native_build_cache_changes_when_sysroot_contents_change() {
        let root = std::env::temp_dir().join(format!("flux-sysroot-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("include")).expect("sysroot should be writable");
        let header = root.join("include/feature.h");
        std::fs::write(&header, "#define FEATURE 1\n").expect("sysroot header should be writable");
        let target = NativeTargetOptions {
            triple: None,
            sysroot: Some(root.clone()),
        };
        let first = native_build_cache_path_configured(
            "int main(void) { return 0; }",
            BuildMode::Release,
            NativeInstrumentation::None,
            &target,
            "clang=stable",
            &[],
            &[],
            false,
        );
        std::fs::write(&header, "#define FEATURE 2\n").expect("sysroot header should change");
        let second = native_build_cache_path_configured(
            "int main(void) { return 0; }",
            BuildMode::Release,
            NativeInstrumentation::None,
            &target,
            "clang=stable",
            &[],
            &[],
            false,
        );
        assert_ne!(first, second);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn native_package_libraries_and_search_paths_link_real_linux_symbols() {
        let root =
            std::env::temp_dir().join(format!("flux-native-package-link-{}", std::process::id()));
        std::fs::create_dir_all(root.join("native"))
            .expect("native link test directory should be writable");
        let native_source = root.join("native/native.c");
        let native_library = root.join("native/libfluxnative.so");
        std::fs::write(
            &native_source,
            "#include <stdint.h>\nint64_t flux_native_double(int64_t value) { return value * 2; }\n",
        )
        .expect("native test source should be writable");
        let clang = std::process::Command::new("clang")
            .args(["-shared", "-fPIC"])
            .arg(&native_source)
            .arg("-o")
            .arg(&native_library)
            .status()
            .expect("clang should build the native test library");
        assert!(clang.success());

        std::fs::write(root.join("main.flux"), "fn main() -> i64 { return 0 }\n")
            .expect("native package entry should be writable");
        std::fs::write(
            root.join("flux.toml"),
            "[package]\nformat_version = 1\nname = \"native-link-test\"\nentry = \"main.flux\"\n\n[native]\nplugin = true\nlibraries = [\"fluxnative\"]\nsearch_paths = [\"native\"]\n",
        )
        .expect("native package manifest should be writable");
        let native = native_package_config_for_target(&root)
            .unwrap_or_else(|_| panic!("native package manifest should parse"))
            .expect("package target should expose native config");

        let binary = root.join("app");
        let generated = "#include <stdint.h>\nextern int64_t flux_native_double(int64_t);\nint main(void) { return (int)flux_native_double(21); }\n";
        build_native_configured(
            generated,
            &binary,
            BuildMode::Release,
            NativeInstrumentation::None,
            &NativeTargetOptions::default(),
            Some(&native),
            false,
        )
        .expect("manifest native library flags should reach clang");
        let status = std::process::Command::new(&binary)
            .env("LD_LIBRARY_PATH", root.join("native"))
            .status()
            .expect("linked native test executable should run");
        assert_eq!(status.code(), Some(42));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn android_native_link_args_include_manifest_native_package() {
        let manifest = crate::project::PackageManifest {
            linux: crate::project::LinuxPackageConfig::default(),
            format_version: crate::project::PACKAGE_FORMAT_VERSION,
            name: "android-native-link".to_string(),
            version: Some("1.0.0".to_string()),
            entry: std::path::PathBuf::from("src/main.flux"),
            path: std::path::PathBuf::from("/tmp/android-native-link/flux.toml"),
            assets: None,
            dependencies: std::collections::BTreeMap::new(),
            constants: std::collections::BTreeMap::new(),
            translations: std::collections::BTreeMap::new(),
            native: crate::project::NativePackageConfig {
                plugin: true,
                libraries: vec!["camera2ndk".to_string(), "mediandk".to_string()],
                search_paths: vec![
                    std::path::PathBuf::from("/tmp/android-native-link/native/arm64-v8a"),
                    std::path::PathBuf::from("/tmp/android-native-link/vendor"),
                ],
            },
            platform: crate::project::PlatformPackageConfig::default(),
            android: crate::project::AndroidPackageConfig {
                application_id: "app.flux.androidnativelink".to_string(),
                version_code: 1,
                min_sdk: 23,
                target_sdk: 36,
                permissions: vec![],
                deep_links: vec![],
                keystore: None,
                key_alias: None,
            },
            workspace_members: Vec::new(),
        };

        assert_eq!(
            android_native_link_args(&manifest),
            vec![
                "-L/tmp/android-native-link/native/arm64-v8a".to_string(),
                "-L/tmp/android-native-link/vendor".to_string(),
                "-lcamera2ndk".to_string(),
                "-lmediandk".to_string(),
            ]
        );
    }

    #[test]
    fn native_module_partitioning_rejects_shared_mutable_runtime_state() {
        let stateful = "#include <stdint.h>\nstatic int64_t flux__shared = 0;\nint64_t flux__fn_left(void);\nint64_t flux__fn_right(void);\n#line 1 \"/tmp/left.flux\"\nint64_t flux__fn_left(void) { return 1; }\n#line 1 \"/tmp/right.flux\"\nint64_t flux__fn_right(void) { return 2; }\n";
        assert!(
            partition_native_c_by_source(stateful).is_none(),
            "module partitioning must fall back when translation units would duplicate mutable runtime state"
        );

        let scalar = "#include <stdint.h>\nint64_t flux__fn_left(void);\nint64_t flux__fn_right(void);\n#line 1 \"/tmp/left.flux\"\nint64_t flux__fn_left(void) { return 1; }\n#line 1 \"/tmp/right.flux\"\nint64_t flux__fn_right(void) { return 2; }\n";
        assert_eq!(
            partition_native_c_by_source(scalar)
                .expect("independent scalar modules should be partitionable")
                .len(),
            2
        );

        let aggregate = "#include <stdint.h>\nstruct flux__type_Pair { int64_t left; int64_t right; };\nstruct flux__type_Pair flux__fn_left(void);\nint64_t flux__fn_right(struct flux__type_Pair value);\n#line 1 \"/tmp/left.flux\"\nstruct flux__type_Pair flux__fn_left(void) { return (struct flux__type_Pair){1, 2}; }\n#line 1 \"/tmp/right.flux\"\nint64_t flux__fn_right(struct flux__type_Pair value) { return value.right; }\n";
        assert_eq!(
            partition_native_c_by_source(aggregate)
                .expect(
                    "shared aggregate declarations are safe to duplicate across translation units"
                )
                .len(),
            2
        );

        let sqlite = "#include <stdbool.h>\n#include <stdint.h>\n#define FLUX__SQLITE_MAX_DATABASES 256\nstruct flux__sqlite_slot { void *database; uint32_t generation; };\nstatic struct flux__sqlite_slot flux__sqlite_slots[FLUX__SQLITE_MAX_DATABASES];\nstatic inline void flux__sqlite_register_cleanup(void) {\n    static bool registered = false;\n    if (registered) return;\n    registered = true;\n}\nint64_t flux__fn_left(void);\nint64_t flux__fn_right(void);\n#line 1 \"/tmp/left.flux\"\nint64_t flux__fn_left(void) { return 1; }\n#line 1 \"/tmp/right.flux\"\nint64_t flux__fn_right(void) { return 2; }\n";
        let sqlite_units = partition_native_c_by_source(sqlite)
            .expect("SQLite registry state should move into one shared runtime unit");
        assert_eq!(sqlite_units.len(), 3);
        assert_eq!(
            sqlite_units
                .iter()
                .filter(|unit| {
                    unit.lines().any(|line| {
                        line == "struct flux__sqlite_slot flux__sqlite_slots[FLUX__SQLITE_MAX_DATABASES];"
                    })
                })
                .count(),
            1,
            "the SQLite handle registry must have exactly one process-wide definition"
        );
        assert_eq!(
            sqlite_units
                .iter()
                .filter(|unit| {
                    unit.lines()
                        .any(|line| line == "bool flux__sqlite_cleanup_registered = false;")
                })
                .count(),
            1,
            "cleanup registration must also remain process-wide"
        );

        let network = "#include <stdbool.h>\n#include <stddef.h>\n#include <stdatomic.h>\nstatic int flux__net_owned_sockets[256];\nstatic size_t flux__net_owned_socket_count = 0;\nstatic bool flux__net_owned_sockets_registered = false;\nstatic atomic_flag flux__net_owned_sockets_lock = ATOMIC_FLAG_INIT;\nint64_t flux__fn_left(void);\nint64_t flux__fn_right(void);\n#line 1 \"/tmp/left.flux\"\nint64_t flux__fn_left(void) { return 1; }\n#line 1 \"/tmp/right.flux\"\nint64_t flux__fn_right(void) { return 2; }\n";
        let network_units = partition_native_c_by_source(network)
            .expect("network socket ownership state should move into one shared runtime unit");
        assert_eq!(network_units.len(), 3);
        assert_eq!(
            network_units
                .iter()
                .filter(|unit| unit
                    .lines()
                    .any(|line| line == "int flux__net_owned_sockets[256];"))
                .count(),
            1,
            "the network socket registry must have exactly one process-wide definition"
        );
        assert_eq!(
            network_units
                .iter()
                .filter(|unit| unit.lines().any(|line| {
                    line == "atomic_flag flux__net_owned_sockets_lock = ATOMIC_FLAG_INIT;"
                }))
                .count(),
            1,
            "the network socket registry lock must have exactly one process-wide definition"
        );
        assert_eq!(
            network_units
                .iter()
                .filter(|unit| unit
                    .lines()
                    .any(|line| line == "size_t flux__net_owned_socket_count = 0;"))
                .count(),
            1,
            "the network socket count must have exactly one process-wide definition"
        );

        let tls = "#include <stdbool.h>\n#include <stdint.h>\nstruct flux__tls_slot { int socket; bool used; };\nstruct flux__tls_resumption_slot { bool used; };\nstatic struct flux__tls_slot flux__tls_slots[64];\nstatic struct flux__tls_resumption_slot flux__tls_resumption_slots[64];\nstatic bool flux__tls_cleanup_registered = false;\nint64_t flux__fn_left(void);\nint64_t flux__fn_right(void);\n#line 1 \"/tmp/left.flux\"\nint64_t flux__fn_left(void) { return 1; }\n#line 1 \"/tmp/right.flux\"\nint64_t flux__fn_right(void) { return 2; }\n";
        let tls_units = partition_native_c_by_source(tls)
            .expect("TLS session state should move into one shared runtime unit");
        assert_eq!(tls_units.len(), 3);
        assert_eq!(
            tls_units
                .iter()
                .filter(|unit| unit
                    .lines()
                    .any(|line| line == "struct flux__tls_slot flux__tls_slots[64];"))
                .count(),
            1,
            "the TLS session registry must have exactly one process-wide definition"
        );
        assert_eq!(
            tls_units
                .iter()
                .filter(|unit| unit
                    .lines()
                    .any(|line| line == "bool flux__tls_cleanup_registered = false;"))
                .count(),
            1,
            "TLS cleanup registration must have exactly one process-wide definition"
        );

        let websocket = "#include <stdbool.h>\n#include <stdint.h>\n#include <stddef.h>\n#include <stdatomic.h>\nstruct flux__websocket_session_role { int socket; bool client; };\nstatic struct flux__websocket_session_role flux__websocket_sessions[256];\nstatic size_t flux__websocket_session_count = 0;\nstatic atomic_flag flux__websocket_sessions_lock = ATOMIC_FLAG_INIT;\nint64_t flux__fn_left(void);\nint64_t flux__fn_right(void);\n#line 1 \"/tmp/left.flux\"\nint64_t flux__fn_left(void) { return 1; }\n#line 1 \"/tmp/right.flux\"\nint64_t flux__fn_right(void) { return 2; }\n";
        let websocket_units = partition_native_c_by_source(websocket)
            .expect("WebSocket client mode state should move into one shared runtime unit");
        assert_eq!(websocket_units.len(), 3);
        assert_eq!(
            websocket_units
                .iter()
                .filter(|unit| unit.lines().any(|line| line
                    == "struct flux__websocket_session_role flux__websocket_sessions[256];"))
                .count(),
            1,
            "the WebSocket session-role table must have exactly one process-wide definition"
        );
        assert_eq!(
            websocket_units
                .iter()
                .filter(|unit| unit
                    .lines()
                    .any(|line| { line == "size_t flux__websocket_session_count = 0;" }))
                .count(),
            1,
            "the WebSocket session-role count must have exactly one process-wide definition"
        );
        assert_eq!(
            websocket_units
                .iter()
                .filter(|unit| unit.lines().any(|line| {
                    line == "atomic_flag flux__websocket_sessions_lock = ATOMIC_FLAG_INIT;"
                }))
                .count(),
            1,
            "the WebSocket session-role lock must have exactly one process-wide definition"
        );

        let linux_secure = "#include <stdint.h>\ntypedef struct { const char *name; int flags; struct { const char *name; int type; } attributes[3]; } SecretSchema;\n#define SECRET_SCHEMA_NONE 0\n#define SECRET_SCHEMA_ATTRIBUTE_STRING 1\nstatic const SecretSchema flux__linux_secure_schema = { .name = \"app.flux.secure\", .flags = SECRET_SCHEMA_NONE, .attributes = { { \"application\", SECRET_SCHEMA_ATTRIBUTE_STRING }, { \"key\", SECRET_SCHEMA_ATTRIBUTE_STRING }, { NULL, 0 } } };\nint64_t flux__fn_left(void);\nint64_t flux__fn_right(void);\n#line 1 \"/tmp/left.flux\"\nint64_t flux__fn_left(void) { return 1; }\n#line 1 \"/tmp/right.flux\"\nint64_t flux__fn_right(void) { return 2; }\n";
        let linux_secure_units = partition_native_c_by_source(linux_secure)
            .expect("the Linux Secret Service schema should move into one shared runtime unit");
        assert_eq!(linux_secure_units.len(), 3);
        assert_eq!(
            linux_secure_units
                .iter()
                .filter(|unit| unit.lines().any(|line| {
                    line.starts_with("const SecretSchema flux__linux_secure_schema =")
                }))
                .count(),
            1,
            "the Linux Secret Service schema must have exactly one process-wide definition"
        );

        let time_zone = "#include <stdint.h>\n#if defined(__GLIBC__)\nstatic volatile int flux_time_zone_transaction_lock = 0;\n#endif\nint64_t flux__fn_left(void);\nint64_t flux__fn_right(void);\n#line 1 \"/tmp/left.flux\"\nint64_t flux__fn_left(void) { return 1; }\n#line 1 \"/tmp/right.flux\"\nint64_t flux__fn_right(void) { return 2; }\n";
        let time_zone_units = partition_native_c_by_source(time_zone)
            .expect("the named-time-zone lock should move into one shared runtime unit");
        assert_eq!(time_zone_units.len(), 3);
        assert_eq!(
            time_zone_units
                .iter()
                .filter(|unit| {
                    unit.lines()
                        .any(|line| line == "volatile int flux_time_zone_transaction_lock = 0;")
                })
                .count(),
            1,
            "the named-time-zone transaction lock must have exactly one process-wide definition"
        );

        let channel = "#include <pthread.h>\n#include <stdint.h>\nstruct flux__channel_state { int64_t id; struct flux__channel_state *next; };\nstatic pthread_mutex_t flux__channel_registry_mutex = PTHREAD_MUTEX_INITIALIZER;\nstatic struct flux__channel_state *flux__channel_head = NULL;\nstatic int64_t flux__channel_next_id = INT64_C(1);\nint64_t flux__fn_left(void);\nint64_t flux__fn_right(void);\n#line 1 \"/tmp/left.flux\"\nint64_t flux__fn_left(void) { return 1; }\n#line 1 \"/tmp/right.flux\"\nint64_t flux__fn_right(void) { return 2; }\n";
        let channel_units = partition_native_c_by_source(channel)
            .expect("the channel registry should move into one shared runtime unit");
        assert_eq!(channel_units.len(), 3);
        assert_eq!(
            channel_units
                .iter()
                .filter(|unit| {
                    unit.lines()
                        .any(|line| line == "int64_t flux__channel_next_id = INT64_C(1);")
                })
                .count(),
            1,
            "the channel registry must have exactly one process-wide handle sequence"
        );

        let worker = "#include <pthread.h>\n#include <stdint.h>\nstruct flux__worker_state { int64_t id; struct flux__worker_state *next; };\nstatic pthread_mutex_t flux__worker_mutex = PTHREAD_MUTEX_INITIALIZER;\nstatic pthread_cond_t flux__worker_changed = PTHREAD_COND_INITIALIZER;\nstatic struct flux__worker_state *flux__worker_head = NULL;\nstatic int64_t flux__worker_next_id = INT64_C(1);\nstatic int64_t flux__worker_next_scope_id = INT64_C(-1);\nstatic _Thread_local int64_t flux__worker_current_id = INT64_C(0);\nstatic _Thread_local const char *flux__worker_current_error = NULL;\nint64_t flux__fn_left(void);\nint64_t flux__fn_right(void);\n#line 1 \"/tmp/left.flux\"\nint64_t flux__fn_left(void) { return 1; }\n#line 1 \"/tmp/right.flux\"\nint64_t flux__fn_right(void) { return 2; }\n";
        let worker_units = partition_native_c_by_source(worker)
            .expect("the worker registry should move into one shared runtime unit");
        assert_eq!(worker_units.len(), 3);
        assert_eq!(
            worker_units
                .iter()
                .filter(|unit| {
                    unit.lines()
                        .any(|line| line == "int64_t flux__worker_next_id = INT64_C(1);")
                })
                .count(),
            1,
            "the worker registry must have exactly one process-wide handle sequence"
        );
        assert_eq!(
            worker_units
                .iter()
                .filter(|unit| {
                    unit.lines().any(|line| {
                        line == "_Thread_local int64_t flux__worker_current_id = INT64_C(0);"
                    })
                })
                .count(),
            1,
            "the current worker identity must have exactly one external thread-local definition"
        );

        let test_clock = "#include <stdint.h>\nstatic int64_t flux__test_clock_millis = 0;\nint64_t flux__fn_left(void);\nint64_t flux__fn_right(void);\n#line 1 \"/tmp/left.flux\"\nint64_t flux__fn_left(void) { return 1; }\n#line 1 \"/tmp/right.flux\"\nint64_t flux__fn_right(void) { return 2; }\n";
        let test_clock_units = partition_native_c_by_source(test_clock)
            .expect("the deterministic test clock should move into one shared runtime unit");
        assert_eq!(test_clock_units.len(), 3);
        assert_eq!(
            test_clock_units
                .iter()
                .filter(|unit| unit
                    .lines()
                    .any(|line| line == "int64_t flux__test_clock_millis = 0;"))
                .count(),
            1,
            "the deterministic test clock must have exactly one process-wide definition"
        );

        let process_termination = "#include <stdbool.h>\n#include <signal.h>\nstatic volatile sig_atomic_t flux__process_termination_flag = 0;\nstatic bool flux__process_termination_handlers_installed = false;\nint64_t flux__fn_left(void);\nint64_t flux__fn_right(void);\n#line 1 \"/tmp/left.flux\"\nint64_t flux__fn_left(void) { return 1; }\n#line 1 \"/tmp/right.flux\"\nint64_t flux__fn_right(void) { return 2; }\n";
        let process_termination_units = partition_native_c_by_source(process_termination)
            .expect("process termination state should move into one shared runtime unit");
        assert_eq!(process_termination_units.len(), 3);
        assert_eq!(
            process_termination_units
                .iter()
                .filter(|unit| unit.lines().any(|line| {
                    line == "volatile sig_atomic_t flux__process_termination_flag = 0;"
                }))
                .count(),
            1,
            "the termination signal flag must have exactly one process-wide definition"
        );
        assert_eq!(
            process_termination_units
                .iter()
                .filter(|unit| unit.lines().any(|line| {
                    line == "bool flux__process_termination_handlers_installed = false;"
                }))
                .count(),
            1,
            "termination handler installation state must have exactly one process-wide definition"
        );

        let async_debug = "#include <stdbool.h>\n#include <pthread.h>\n#include <stdint.h>\n#ifdef FLUX_DEBUG_METADATA\nstruct flux__debug_task_record { struct flux__debug_task_record *next; };\nstatic pthread_mutex_t flux__debug_task_mutex = PTHREAD_MUTEX_INITIALIZER;\nstatic struct flux__debug_task_record *flux__debug_task_head = NULL;\n#endif\nint64_t flux__fn_left(void);\nint64_t flux__fn_right(void);\n#line 1 \"/tmp/left.flux\"\nint64_t flux__fn_left(void) { return 1; }\n#line 1 \"/tmp/right.flux\"\nint64_t flux__fn_right(void) { return 2; }\n";
        let async_debug_units = partition_native_c_by_source(async_debug)
            .expect("the async debug-task registry should move into one shared runtime unit");
        assert_eq!(async_debug_units.len(), 3);
        assert_eq!(
            async_debug_units
                .iter()
                .filter(|unit| unit.lines().any(|line| {
                    line == "pthread_mutex_t flux__debug_task_mutex = PTHREAD_MUTEX_INITIALIZER;"
                }))
                .count(),
            1,
            "the async debug-task mutex must have exactly one process-wide definition"
        );
        assert_eq!(
            async_debug_units
                .iter()
                .filter(|unit| {
                    unit.lines().any(|line| {
                        line == "struct flux__debug_task_record *flux__debug_task_head = NULL;"
                    })
                })
                .count(),
            1,
            "the async debug-task list must have exactly one process-wide definition"
        );

        let locale_buffers = "#include <stdint.h>\nstatic _Thread_local char flux__locale_language_buffer[32];\nstatic _Thread_local char flux__locale_region_buffer[32];\nint64_t flux__fn_left(void);\nint64_t flux__fn_right(void);\n#line 1 \"/tmp/left.flux\"\nint64_t flux__fn_left(void) { return 1; }\n#line 1 \"/tmp/right.flux\"\nint64_t flux__fn_right(void) { return 2; }\n";
        let locale_units = partition_native_c_by_source(locale_buffers)
            .expect("locale scratch buffers should move into one shared runtime unit");
        assert_eq!(locale_units.len(), 3);
        assert_eq!(
            locale_units
                .iter()
                .filter(|unit| unit
                    .lines()
                    .any(|line| line == "_Thread_local char flux__locale_language_buffer[32];"))
                .count(),
            1,
            "the locale language buffer must have exactly one thread-local definition"
        );
        assert_eq!(
            locale_units
                .iter()
                .filter(|unit| unit
                    .lines()
                    .any(|line| line == "_Thread_local char flux__locale_region_buffer[32];"))
                .count(),
            1,
            "the locale region buffer must have exactly one thread-local definition"
        );

        let json = "#include <stdint.h>\nstatic _Thread_local const char *flux__json_capture_value;\nstatic _Thread_local char flux__json_token_buffer[65537];\nstatic _Thread_local char flux__json_capture_buffer[393217];\nint64_t flux__fn_left(void);\nint64_t flux__fn_right(void);\n#line 1 \"/tmp/left.flux\"\nint64_t flux__fn_left(void) { return 1; }\n#line 1 \"/tmp/right.flux\"\nint64_t flux__fn_right(void) { return 2; }\n";
        let json_units = partition_native_c_by_source(json)
            .expect("JSON thread-local scratch state should move into one shared runtime unit");
        assert_eq!(json_units.len(), 3);
        assert_eq!(
            json_units
                .iter()
                .filter(|unit| unit.lines().any(
                    |line| line == "_Thread_local const char *flux__json_capture_value = NULL;"
                ))
                .count(),
            1,
            "the JSON capture pointer must have exactly one external thread-local definition"
        );
        assert_eq!(
            json_units
                .iter()
                .filter(|unit| unit
                    .lines()
                    .any(|line| line == "_Thread_local char flux__json_token_buffer[65537];"))
                .count(),
            1,
            "the JSON token scratch buffer must have exactly one external thread-local definition"
        );
        assert_eq!(
            json_units
                .iter()
                .filter(|unit| unit
                    .lines()
                    .any(|line| line == "_Thread_local char flux__json_capture_buffer[393217];"))
                .count(),
            1,
            "the JSON capture scratch buffer must have exactly one external thread-local definition"
        );
    }

    #[test]
    fn native_module_partitioning_splits_root_functions_from_program_runtime() {
        let generated = "#include <stdint.h>\nint64_t flux__fn_imported(void);\nstatic inline int64_t flux__fn_local(void);\n#line 1 \"/tmp/imported.flux\"\nint64_t flux__fn_imported(void) { return 3; }\n#line 1 \"/tmp/main.flux\"\nstatic inline int64_t flux__fn_local(void) { return flux__fn_imported() + 4; }\n#line 5 \"/tmp/main.flux\"\nint main(void) { return (int)flux__fn_local(); }\n";
        let units = partition_native_c_by_source(generated)
            .expect("root functions should split from a multi-source program runtime");
        assert_eq!(units.len(), 3);
        assert_eq!(
            units
                .iter()
                .filter(|unit| unit.contains("flux__fn_imported(void) { return 3; }"))
                .count(),
            1
        );
        assert_eq!(
            units
                .iter()
                .filter(|unit| unit
                    .contains("flux__fn_local(void) { return flux__fn_imported() + 4; }"))
                .count(),
            1
        );
        assert_eq!(
            units
                .iter()
                .filter(|unit| unit.contains("int main(void)"))
                .count(),
            1
        );
    }

    #[test]
    fn native_single_source_function_partitioning_externalizes_safe_private_dependencies() {
        let generated = "#include <stdint.h>\nstatic inline int64_t flux__fn_private(void);\nint64_t flux__fn_public(void);\n#line 1 \"/tmp/main.flux\"\nint64_t flux__fn_public(void) { return flux__fn_private(); }\n#line 5 \"/tmp/main.flux\"\nstatic inline int64_t flux__fn_private(void) { return 7; }\n#line 9 \"/tmp/main.flux\"\nint main(void) { return (int)flux__fn_public(); }\n";
        let units = partition_native_c_by_source(generated)
            .expect("safe private dependency chains should split into native function objects");
        assert_eq!(units.len(), 3);
        assert!(
            units
                .iter()
                .all(|unit| !unit.contains("static inline int64_t flux__fn_private"))
        );
        assert!(units.iter().any(|unit| {
            unit.contains("int64_t flux__fn_private(void) { return 7; }")
                && !unit.contains("int main(void)")
        }));
        assert!(units.iter().any(|unit| {
            unit.contains("int64_t flux__fn_public(void) { return flux__fn_private(); }")
                && !unit.contains("int main(void)")
        }));

        let malformed_closure_dependency = "#include <stdint.h>\nstatic inline int64_t flux__fn_private(void);\n#line 1 \"/tmp/main.flux\"\nstatic inline int64_t flux__fn_private(void) { return flux__lambda_1_1_1(); }\n#line 5 \"/tmp/main.flux\"\nint main(void) { return (int)flux__fn_private(); }\n";
        assert!(
            partition_native_c_by_source(malformed_closure_dependency).is_none(),
            "an unresolved generated helper dependency must keep the monolithic path"
        );

        let closure_dependent = "#include <stdint.h>\nstatic inline int64_t flux__fn_private(void);\nstatic int64_t flux__lambda_1_1_1(void);\n#line 1 \"/tmp/main.flux\"\nstatic int64_t flux__lambda_1_1_1(void) { return 7; }\n#line 5 \"/tmp/main.flux\"\nstatic inline int64_t flux__fn_private(void) { return flux__lambda_1_1_1(); }\n#line 9 \"/tmp/main.flux\"\nint main(void) { return (int)flux__fn_private(); }\n";
        let closure_units = partition_native_c_by_source(closure_dependent)
            .expect("generated closure helpers should partition with their callers");
        assert_eq!(closure_units.len(), 3);
        assert!(closure_units.iter().all(|unit| {
            !unit.contains("static int64_t flux__lambda_1_1_1")
                && !unit.contains("static inline int64_t flux__fn_private")
        }));
        assert!(closure_units.iter().any(|unit| {
            unit.contains("int64_t flux__lambda_1_1_1(void) { return 7; }")
                && !unit.contains("int main(void)")
        }));
        assert!(closure_units.iter().any(|unit| {
            unit.contains("int64_t flux__fn_private(void) { return flux__lambda_1_1_1(); }")
                && !unit.contains("int main(void)")
        }));

        let async_dependent = "#include <stdint.h>\nstatic int64_t flux__async_body_compute(void);\nstatic void *flux__async_run_compute(void *flux__opaque);\nstatic int64_t flux__async_start_compute(void);\nstatic void flux__async_resume_main(void *flux__context, void *flux__child);\n#line 1 \"/tmp/worker.flux\"\nstatic int64_t flux__async_body_compute(void) { return 7; }\nstatic void *flux__async_run_compute(void *flux__opaque) { (void)flux__opaque; return (void *)(intptr_t)flux__async_body_compute(); }\nstatic int64_t flux__async_start_compute(void) { return flux__async_body_compute(); }\n#line 1 \"/tmp/main.flux\"\nstatic void flux__async_resume_main(void *flux__context, void *flux__child) { (void)flux__context; (void)flux__child; (void)flux__async_start_compute(); }\nint main(void) { flux__async_resume_main(NULL, NULL); return 0; }\n";
        let async_units = partition_native_c_by_source(async_dependent)
            .expect("generated async helpers should partition with external linkage");
        assert_eq!(async_units.len(), 5);
        assert!(
            async_units
                .iter()
                .all(|unit| !unit.contains("static int64_t flux__async_start_compute"))
        );
        assert!(async_units.iter().all(|unit| {
            !unit.contains("static int64_t flux__async_body_compute(void) {")
                && !unit.contains("static void *flux__async_run_compute(void *flux__opaque) {")
                && !unit.contains("static int64_t flux__async_start_compute(void) {")
                && !unit.contains(
                    "static void flux__async_resume_main(void *flux__context, void *flux__child) {",
                )
        }));
        assert!(async_units.iter().any(|unit| {
            unit.contains("int64_t flux__async_body_compute(void) { return 7; }")
                && !unit.contains("int main(void)")
        }));
        assert!(async_units.iter().any(|unit| {
            unit.contains("void flux__async_resume_main(void *flux__context, void *flux__child)")
                && unit
                    .contains("int main(void) { flux__async_resume_main(NULL, NULL); return 0; }")
                && !unit.contains("return 7")
        }));

        let independent = "#include <stdint.h>\nint64_t flux__fn_public(void);\n#line 1 \"/tmp/main.flux\"\nint64_t flux__fn_public(void) { const char *brace = \"{ still text }\"; (void)brace; return 7; }\n#line 5 \"/tmp/main.flux\"\nint main(void) { return (int)flux__fn_public(); }\n";
        let units = partition_native_c_by_source(independent)
            .expect("an independent public function should split from a single-source program");
        assert_eq!(units.len(), 2);
        assert!(
            units
                .iter()
                .any(|unit| unit.contains("return 7") && !unit.contains("int main(void)"))
        );
        assert!(
            units
                .iter()
                .any(|unit| unit.contains("int main(void)") && !unit.contains("return 7"))
        );
    }

    #[test]
    fn development_ui_string_patch_uses_bounded_versioned_binary_records() {
        let root = std::env::temp_dir().join(format!(
            "flux-development-ui-patch-record-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("patch record directory should be writable");
        let path = root.join("reload.patch");
        let patch = vec![
            crate::project::DevelopmentUiStringPatch {
                element: "title".to_string(),
                property: "text".to_string(),
                value: "Ready".to_string(),
            },
            crate::project::DevelopmentUiStringPatch {
                element: "action".to_string(),
                property: "tooltip".to_string(),
                value: "Run this".to_string(),
            },
        ];

        write_development_ui_string_patch(&path, &patch)
            .expect("development UI string patch should be writable");

        let mut expected = b"FLXP".to_vec();
        expected.extend_from_slice(&2_u32.to_ne_bytes());
        expected.extend_from_slice(&2_u32.to_ne_bytes());
        for (name, property, value) in [
            ("title", "text", "Ready"),
            ("action", "tooltip", "Run this"),
        ] {
            expected.extend_from_slice(&(name.len() as u32).to_ne_bytes());
            expected.extend_from_slice(&(property.len() as u32).to_ne_bytes());
            expected.extend_from_slice(&(value.len() as u32).to_ne_bytes());
            expected.extend_from_slice(name.as_bytes());
            expected.extend_from_slice(property.as_bytes());
            expected.extend_from_slice(value.as_bytes());
        }
        assert_eq!(
            std::fs::read(&path).expect("patch record should be readable"),
            expected
        );

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn cached_native_objects_are_staged_before_linking() {
        let root = std::env::temp_dir().join(format!(
            "flux-native-cache-stage-{}-{}",
            std::process::id(),
            std::thread::current().name().unwrap_or("test")
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("cache staging directory should be writable");
        let cache = root.join("cached.o");
        let output = root.join("program");
        std::fs::write(&cache, b"cached-object").expect("cached object should be writable");

        let staged = stage_native_cached_object(&cache, &output, "module source")
            .expect("valid cached objects should stage for an active link");
        std::fs::remove_file(&cache).expect("cache eviction fixture should remove original object");

        assert_eq!(
            std::fs::read(&staged).expect("staged link object should survive cache eviction"),
            b"cached-object"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn native_cache_pruning_bounds_artifacts_and_sidecars() {
        let root = std::env::temp_dir().join(format!(
            "flux-native-cache-prune-{}-{}",
            std::process::id(),
            std::thread::current().name().unwrap_or("test")
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("cache prune directory should be writable");

        let first = root.join("first.o");
        let second = root.join("second.o");
        let protected = root.join("protected.o");
        for path in [&first, &second, &protected] {
            std::fs::write(path, path.to_string_lossy().as_bytes())
                .expect("cache artifact should be writable");
            write_native_cache_metadata(path).expect("cache metadata should be writable");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        prune_native_cache_directory(
            Some(&root),
            Some("o"),
            &protected,
            2,
            std::time::Duration::ZERO,
        );

        assert!(!first.exists(), "oldest cache artifact should be pruned");
        assert!(
            !super::native_cache_metadata_path(&first).exists(),
            "pruning must remove the artifact sidecar"
        );
        assert!(second.exists(), "newer cache artifact should be retained");
        assert!(
            protected.exists(),
            "active cache artifact must remain protected"
        );
        assert!(super::native_cache_metadata_path(&second).exists());
        assert!(super::native_cache_metadata_path(&protected).exists());

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn native_build_cache_metadata_rejects_corrupt_entries() {
        let root = std::env::temp_dir().join(format!(
            "flux-native-cache-integrity-{}-{}",
            std::process::id(),
            std::thread::current().name().unwrap_or("test")
        ));
        std::fs::create_dir_all(&root).expect("cache test directory should be writable");
        let cache = root.join("artifact");
        std::fs::write(&cache, b"native-binary-v1").expect("cache artifact should be writable");
        write_native_cache_metadata(&cache).expect("cache metadata should be writable");
        assert!(native_cache_entry_is_valid(&cache));

        std::fs::write(&cache, b"native-binary-v2").expect("cache artifact should be replaceable");
        assert!(!native_cache_entry_is_valid(&cache));

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn package_artifact_names_include_explicit_native_target() {
        assert_eq!(
            package_artifact_name("demo", Some("1.2.3"), Some("aarch64-unknown-linux-gnu"))
                .unwrap_or_else(|_| panic!("target-labelled package name should be valid")),
            "demo-1.2.3-aarch64-unknown-linux-gnu"
        );
    }

    #[test]
    fn debug_options_accept_repeated_breakpoints_and_run() {
        let options = debug_options(&[
            "examples/branches.flux".to_string(),
            "--break".to_string(),
            "examples/branches.flux:3".to_string(),
            "-b".to_string(),
            "classify".to_string(),
            "--run".to_string(),
        ])
        .expect("debug options should parse");
        assert_eq!(
            options.target,
            std::path::Path::new("examples/branches.flux")
        );
        assert_eq!(
            options.breakpoints,
            [
                "examples/branches.flux:3".to_string(),
                "classify".to_string()
            ]
        );
        assert!(options.run_immediately);
        assert!(debug_options(&["--run".to_string()]).is_err());
        assert!(
            debug_options(&["examples/branches.flux".to_string(), "--break".to_string(),]).is_err()
        );
    }

    #[cfg(unix)]
    #[test]
    fn bounded_command_output_returns_ready_processes_and_times_out_stalls() {
        let ready = output_with_timeout(
            std::process::Command::new("sh").args(["-c", "printf ready"]),
            std::time::Duration::from_secs(1),
        )
        .expect("ready command should launch")
        .expect("ready command should finish before its timeout");
        assert!(ready.status.success());
        assert_eq!(String::from_utf8_lossy(&ready.stdout), "ready");

        let started = std::time::Instant::now();
        let stalled = output_with_timeout(
            std::process::Command::new("sh").args(["-c", "sleep 1"]),
            std::time::Duration::from_millis(30),
        )
        .expect("stalled command should launch");
        assert!(stalled.is_none());
        assert!(started.elapsed() < std::time::Duration::from_millis(500));
    }

    #[test]
    fn build_modes_have_distinct_native_optimization_profiles() {
        let debug = BuildMode::Debug.clang_args();
        assert!(debug.contains(&"-O0"));
        assert!(debug.contains(&"-g3"));
        assert!(debug.contains(&"-fno-omit-frame-pointer"));
        assert!(debug.contains(&"-DFLUX_DEBUG_METADATA=1"));
        assert!(!debug.contains(&"-DNDEBUG"));

        let profile = BuildMode::Profile.clang_args();
        assert!(profile.contains(&"-O2"));
        assert!(profile.contains(&"-g"));
        assert!(profile.contains(&"-fno-omit-frame-pointer"));
        assert!(profile.contains(&"-DNDEBUG"));
        assert!(!profile.contains(&"-DFLUX_DEBUG_METADATA=1"));

        let release = BuildMode::Release.clang_args();
        assert!(release.contains(&"-O3"));
        assert!(release.contains(&"-flto"));
        assert!(release.contains(&"-DNDEBUG"));
        assert!(!release.contains(&"-g"));
        assert!(!release.contains(&"-DFLUX_DEBUG_METADATA=1"));
    }

    #[test]
    fn windows_release_lto_selects_lld_linker() {
        let windows = NativeTargetOptions {
            triple: Some("x86_64-pc-windows-msvc".to_string()),
            sysroot: None,
        };
        assert_eq!(
            native_clang_link_args(BuildMode::Release, &windows),
            vec!["-O3", "-flto", "-fuse-ld=lld"]
        );
        assert_eq!(
            native_clang_link_args(BuildMode::Profile, &windows),
            vec!["-O2", "-g"]
        );

        let linux = NativeTargetOptions {
            triple: Some("x86_64-unknown-linux-gnu".to_string()),
            sysroot: None,
        };
        assert_eq!(
            native_clang_link_args(BuildMode::Release, &linux),
            vec!["-O3", "-flto"]
        );
    }

    #[test]
    fn windows_native_system_libraries_follow_reachable_platform_features() {
        let basic = windows_native_system_libraries("CreateWindowExW(");
        assert_eq!(basic, vec!["-luser32"]);
        let dpi_aware = windows_native_system_libraries("CreateWindowExW( GetDeviceCaps(");
        assert_eq!(dpi_aware, vec!["-luser32", "-lgdi32"]);

        let integrated = windows_native_system_libraries(
            "CreateWindowExW( OpenClipboard( GetOpenFileNameW( GetSaveFileNameW( Shell_NotifyIconW( SHBrowseForFolderW( CoTaskMemFree(",
        );
        assert_eq!(
            integrated,
            vec!["-luser32", "-lcomdlg32", "-lshell32", "-lole32"]
        );
        let accessible =
            windows_native_system_libraries("CreateWindowExW( GetDeviceCaps( CoCreateInstance(");
        assert_eq!(accessible, vec!["-luser32", "-lgdi32", "-lole32"]);

        let drag_drop =
            windows_native_system_libraries("CreateWindowExW( DoDragDrop( RegisterDragDrop(");
        assert_eq!(drag_drop, vec!["-luser32", "-lole32"]);

        let tooltips = windows_native_system_libraries("CreateWindowExW( InitCommonControlsEx(");
        assert_eq!(tooltips, vec!["-luser32", "-lcomctl32"]);

        let subclassed_text =
            windows_native_system_libraries("CreateWindowExW( SetWindowSubclass( DefSubclassProc(");
        assert_eq!(subclassed_text, vec!["-luser32", "-lcomctl32"]);

        assert_eq!(
            windows_native_system_libraries("ShellExecuteW("),
            vec!["-lshell32"]
        );
        assert_eq!(
            windows_native_system_libraries("CredWriteW( CredReadW( CredDeleteW("),
            vec!["-ladvapi32"]
        );
        assert!(windows_native_system_libraries("int main(void) { return 0; }").is_empty());
    }

    #[test]
    fn build_options_accept_mode_output_and_native_target_in_any_order() {
        let args = vec![
            "--target".to_string(),
            "x86_64-unknown-linux-gnu".to_string(),
            "--mode".to_string(),
            "profile".to_string(),
            "--sysroot".to_string(),
            "/sdk/sysroot".to_string(),
            "-o".to_string(),
            "app".to_string(),
        ];
        let options = build_options(&args, BuildMode::Release).expect("options should parse");
        assert_eq!(options.mode, BuildMode::Profile);
        assert_eq!(options.output.as_deref(), Some(std::path::Path::new("app")));
        assert!(options.reproducibility.is_none());
        assert_eq!(
            options.native_target.triple.as_deref(),
            Some("x86_64-unknown-linux-gnu")
        );
        assert_eq!(
            options.native_target.sysroot.as_deref(),
            Some(std::path::Path::new("/sdk/sysroot"))
        );
        assert!(!options.locked);

        let locked = build_options(&["--locked".to_string()], BuildMode::Release)
            .expect("locked mode should parse");
        assert!(locked.locked);
        assert!(
            build_options(
                &["--locked".to_string(), "--locked".to_string()],
                BuildMode::Release
            )
            .is_err()
        );

        let default = build_options(&[], BuildMode::Debug).expect("defaults should parse");
        assert_eq!(default.mode, BuildMode::Debug);
        assert!(default.output.is_none());
        assert!(default.reproducibility.is_none());
        assert_eq!(default.native_target, NativeTargetOptions::default());
        assert!(!default.locked);
        assert_eq!(
            default.native_target.codegen_target(),
            if cfg!(target_os = "windows") {
                crate::codegen::NativeTarget::Windows
            } else {
                crate::codegen::NativeTarget::Linux
            }
        );
        let windows = build_options(
            &["--target".to_string(), "x86_64-pc-windows-gnu".to_string()],
            BuildMode::Release,
        )
        .expect("Windows target should parse");
        assert_eq!(
            windows.native_target.codegen_target(),
            crate::codegen::NativeTarget::Windows
        );
        assert!(
            build_options(
                &["--target".to_string(), "linux".to_string()],
                BuildMode::Release
            )
            .is_err()
        );
    }

    #[test]
    fn android_work_manager_maven_metadata_resolves_managed_versions_and_ranges() {
        let pom = r#"<project>
<version>2.11.2</version>
<properties><kotlin.version>2.1.20</kotlin.version></properties>
<dependencyManagement><dependencies>
<dependency><groupId>org.jetbrains.kotlin</groupId><artifactId>kotlin-stdlib</artifactId><version>${kotlin.version}</version></dependency>
</dependencies></dependencyManagement>
<dependencies>
<dependency><groupId>org.jetbrains.kotlin</groupId><artifactId>kotlin-stdlib</artifactId></dependency>
<dependency><groupId>androidx.tracing</groupId><artifactId>tracing</artifactId><version>[1.2.0]</version></dependency>
<dependency><groupId>ignored</groupId><artifactId>test-only</artifactId><version>1</version><scope>test</scope></dependency>
<dependency><groupId>ignored</groupId><artifactId>optional</artifactId><version>1</version><optional>true</optional></dependency>
</dependencies>
</project>"#;
        let dependencies = match super::parse_maven_dependencies(pom) {
            Ok(dependencies) => dependencies,
            Err(_) => panic!("WorkManager Maven metadata should resolve deterministically"),
        };
        assert_eq!(
            dependencies,
            vec![
                (
                    "org.jetbrains.kotlin".to_string(),
                    "kotlin-stdlib".to_string(),
                    "2.1.20".to_string(),
                ),
                (
                    "androidx.tracing".to_string(),
                    "tracing".to_string(),
                    "1.2.0".to_string(),
                ),
            ]
        );
        assert!(super::maven_version_is_newer("2.1.20", "1.8.22"));
        assert!(!super::maven_version_is_newer("1.8.22", "2.1.20"));
    }

    #[test]
    fn android_build_options_parse_target_mode_output_and_abi() {
        let args = vec![
            "package".to_string(),
            "--abi".to_string(),
            "x86_64".to_string(),
            "-o".to_string(),
            "app.apk".to_string(),
            "--mode".to_string(),
            "profile".to_string(),
        ];
        let options =
            android_build_options(&args, BuildMode::Release).expect("Android options should parse");
        assert_eq!(options.target, std::path::Path::new("package"));
        assert_eq!(
            options.output.as_deref(),
            Some(std::path::Path::new("app.apk"))
        );
        assert_eq!(options.mode, BuildMode::Profile);
        assert_eq!(options.abi, AndroidAbi::X86_64);
        assert!(options.abi_explicit);
        assert!(options.device.is_none());
        assert_eq!(options.kind, AndroidArtifactKind::Apk);

        let selected = android_build_options(
            &[
                "package".to_string(),
                "--device".to_string(),
                "192.168.100.200:5555".to_string(),
            ],
            BuildMode::Debug,
        )
        .expect("explicit Android device should parse");
        assert_eq!(selected.device.as_deref(), Some("192.168.100.200:5555"));
        assert_eq!(selected.abi, AndroidAbi::Arm64V8a);
        assert!(!selected.abi_explicit);

        let aab = android_build_options(
            &[
                "package".to_string(),
                "--format".to_string(),
                "aab".to_string(),
            ],
            BuildMode::Release,
        )
        .expect("AAB format should parse");
        assert_eq!(aab.kind, AndroidArtifactKind::Aab);

        let defaults = android_build_options(&["package".to_string()], BuildMode::Debug)
            .expect("Android defaults should parse");
        assert_eq!(defaults.mode, BuildMode::Debug);
        assert_eq!(defaults.abi, AndroidAbi::Arm64V8a);
        assert!(!defaults.abi_explicit);
        assert_eq!(defaults.kind, AndroidArtifactKind::Apk);
        assert!(defaults.device.is_none());
        assert!(defaults.output.is_none());

        let duplicate_device = android_build_options(
            &[
                "package".to_string(),
                "--device".to_string(),
                "phone".to_string(),
                "--device".to_string(),
                "other".to_string(),
            ],
            BuildMode::Debug,
        )
        .expect_err("duplicate Android device selection should fail");
        assert!(duplicate_device.contains("only be specified once"));
    }

    #[test]
    fn android_publish_options_and_play_policy_are_strict() {
        let options = android_publish_options(&[
            "package".to_string(),
            "-o".to_string(),
            "release.aab".to_string(),
            "--json".to_string(),
        ])
        .expect("publish options should parse");
        assert_eq!(options.target, std::path::Path::new("package"));
        assert_eq!(
            options.output.as_deref(),
            Some(std::path::Path::new("release.aab"))
        );
        assert!(options.json);
        assert!(
            android_publish_options(&[
                "package".to_string(),
                "-o".to_string(),
                "release.apk".to_string(),
            ])
            .expect_err("publish output must be an AAB")
            .contains("must end in '.aab'")
        );
        assert!(
            android_publish_options(&["package".to_string(), "--mode".to_string()])
                .expect_err("publish mode is fixed to release")
                .contains("unknown Android publish option")
        );

        let mut manifest = crate::project::PackageManifest {
            linux: crate::project::LinuxPackageConfig::default(),
            format_version: crate::project::PACKAGE_FORMAT_VERSION,
            name: "example".to_string(),
            version: None,
            entry: std::path::PathBuf::from("src/main.flux"),
            path: std::path::PathBuf::from("flux.toml"),
            assets: None,
            dependencies: std::collections::BTreeMap::new(),
            constants: std::collections::BTreeMap::new(),
            translations: std::collections::BTreeMap::new(),
            native: crate::project::NativePackageConfig::default(),
            platform: crate::project::PlatformPackageConfig::default(),
            android: crate::project::AndroidPackageConfig {
                application_id: "app.flux.example".to_string(),
                version_code: 42,
                min_sdk: 23,
                target_sdk: 36,
                permissions: vec![],
                deep_links: vec![],
                keystore: None,
                key_alias: None,
            },
            workspace_members: Vec::new(),
        };
        assert!(
            validate_android_publish_manifest(&manifest)
                .expect_err("publishing requires an explicit version")
                .contains("[package].version")
        );
        manifest.version = Some("1.2.3".to_string());
        manifest.android.target_sdk = 35;
        assert!(
            validate_android_publish_manifest(&manifest)
                .expect_err("phone/tablet publishing requires current target API")
                .contains("target_sdk >= 36")
        );
        manifest.android.target_sdk = 36;
        assert!(
            validate_android_publish_manifest(&manifest)
                .expect_err("publishing may not fall back to the development key")
                .contains("development signing keys are never accepted")
        );
        manifest.android.keystore = Some(std::path::PathBuf::from("upload.jks"));
        manifest.android.key_alias = Some("upload".to_string());
        validate_android_publish_manifest(&manifest)
            .expect("complete publishing metadata should pass static policy checks");

        assert_eq!(json_string("a\\b\"c\n"), "\"a\\\\b\\\"c\\n\"");
    }

    #[test]
    fn windows_publish_options_require_signed_release_identity() {
        let options = windows_publish_options(&[
            "package".to_string(),
            "--certificate".to_string(),
            "publisher.pfx".to_string(),
            "--publisher".to_string(),
            "CN=Flux Publisher".to_string(),
            "-o".to_string(),
            "release.msix".to_string(),
            "--target".to_string(),
            "x86_64-pc-windows-gnu".to_string(),
            "--json".to_string(),
        ])
        .expect("Windows publish options should parse");
        assert_eq!(
            options,
            WindowsPublishOptions {
                target: std::path::PathBuf::from("package"),
                output: Some(std::path::PathBuf::from("release.msix")),
                native_target: "x86_64-pc-windows-gnu".to_string(),
                certificate: std::path::PathBuf::from("publisher.pfx"),
                publisher: "CN=Flux Publisher".to_string(),
                json: true,
            }
        );
        assert!(
            windows_publish_options(&[
                "package".to_string(),
                "--publisher".to_string(),
                "CN=X".to_string()
            ])
            .expect_err("certificate is required")
            .contains("--certificate")
        );
        assert!(
            windows_publish_options(&[
                "package".to_string(),
                "--certificate".to_string(),
                "publisher.pfx".to_string(),
                "--publisher".to_string(),
                "CN=X".to_string(),
                "--target".to_string(),
                "x86_64-unknown-linux-gnu".to_string(),
            ])
            .expect_err("non-Windows target is invalid")
            .contains("Windows target")
        );
        assert!(
            windows_publish_options(&[
                "package".to_string(),
                "--certificate".to_string(),
                "publisher.pfx".to_string(),
                "--publisher".to_string(),
                "CN=X".to_string(),
                "-o".to_string(),
                "release.zip".to_string(),
            ])
            .expect_err("Windows artifacts must be MSIX")
            .contains(".msix")
        );
    }

    #[test]
    fn android_activity_loads_portable_asset_images() {
        let activity = android_activity_java_source("");
        assert!(activity.contains("public void styleImageFit(ImageView view, String fit)"));
        assert!(activity.contains("styleImageFit(view, fit);"));
        assert!(activity.contains("source.startsWith(\"asset://\")"));
        assert!(activity.contains("getAssets().open(assetName)"));
        assert!(activity.contains("Drawable.createFromStream(stream, assetName)"));
        assert!(activity.contains("Drawable.createFromStream(input, assetSource)"));
    }

    #[test]
    fn android_text_input_helpers_preserve_portable_input_semantics() {
        let activity = android_activity_java_source("");
        assert!(activity.contains("public void updateTextInputValue(EditText view, String value)"));
        assert!(activity.contains("if (current.equals(value)) return;"));
        assert!(activity.contains("if (restoringInput) return;"));
        assert!(activity.contains("public void setMaxLength(EditText view, int maxLength)"));
        assert!(activity.contains("maxLength == 0"));
        assert!(activity.contains("? new InputFilter[0]"));
        assert!(activity.contains("Character.isHighSurrogate(current.charAt(end - 1))"));
        assert!(
            activity
                .contains("updateTextInputValue(view, current.subSequence(0, end).toString());")
        );
        assert!(activity.contains(
            "int composingStart = BaseInputConnection.getComposingSpanStart(view.getText());"
        ));
        assert!(activity.contains(
            "int composingEnd = BaseInputConnection.getComposingSpanEnd(view.getText());"
        ));
        assert!(activity.contains(
            "if (composingStart >= 0 && composingEnd > composingStart && composingEnd <= length)"
        ));
    }

    #[test]
    fn package_assets_stage_recursively_under_portable_asset_root() {
        let root = std::env::temp_dir().join(format!(
            "flux-package-assets-stage-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let source = root.join("source");
        let output = root.join("output");
        std::fs::create_dir_all(source.join("horses")).expect("asset source should be writable");
        std::fs::write(source.join("horses/profile.txt"), "neigh\n")
            .expect("asset should be writable");
        let manifest = crate::project::PackageManifest {
            linux: crate::project::LinuxPackageConfig::default(),
            format_version: crate::project::PACKAGE_FORMAT_VERSION,
            name: "example".to_string(),
            version: None,
            entry: root.join("src/main.flux"),
            path: root.join("flux.toml"),
            assets: Some(source),
            dependencies: std::collections::BTreeMap::new(),
            constants: std::collections::BTreeMap::new(),
            translations: std::collections::BTreeMap::new(),
            native: crate::project::NativePackageConfig::default(),
            platform: crate::project::PlatformPackageConfig::default(),
            android: crate::project::AndroidPackageConfig {
                application_id: "app.flux.example".to_string(),
                version_code: 1,
                min_sdk: 23,
                target_sdk: 36,
                permissions: vec![],
                deep_links: vec![],
                keystore: None,
                key_alias: None,
            },
            workspace_members: Vec::new(),
        };

        assert!(matches!(stage_package_assets(&manifest, &output), Ok(true)));
        assert_eq!(
            std::fs::read_to_string(output.join("assets/horses/profile.txt"))
                .expect("staged asset should exist"),
            "neigh\n"
        );
        let android_output = root.join("android-output");
        assert!(matches!(
            stage_android_package_assets(&manifest, &android_output),
            Ok(true)
        ));
        assert_eq!(
            std::fs::read_to_string(android_output.join("assets/horses/profile.txt"))
                .expect("Android-staged asset should exist"),
            "neigh\n"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn android_compile_platform_uses_newest_installed_api_without_changing_target_sdk() {
        let root = std::env::temp_dir().join(format!(
            "flux-android-platform-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        for api in [21_u32, 34, 36] {
            let platform = root.join("platforms").join(format!("android-{api}"));
            std::fs::create_dir_all(&platform).expect("test platform directory should exist");
            std::fs::write(platform.join("android.jar"), [])
                .expect("test android.jar should exist");
        }

        let jar = find_android_compile_jar(&root, 23)
            .ok()
            .expect("newest installed platform should compile a lower target SDK");
        assert!(jar.ends_with("platforms/android-36/android.jar"));
        let exact = find_android_compile_jar(&root, 36)
            .ok()
            .expect("matching installed platform should compile the target SDK");
        assert!(exact.ends_with("platforms/android-36/android.jar"));
        let error = match find_android_compile_jar(&root, 37) {
            Err(CliError::Message(message)) => message,
            Err(CliError::Reported) => panic!("compile-platform lookup should report a message"),
            Ok(_) => panic!("compile platform must not be older than target SDK"),
        };
        assert!(error.contains("API 37 or newer"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn android_manifest_adds_vibrate_permission_only_when_needed() {
        let manifest = crate::project::PackageManifest {
            linux: crate::project::LinuxPackageConfig::default(),
            format_version: crate::project::PACKAGE_FORMAT_VERSION,
            name: "example".to_string(),
            version: Some("1.0.0".to_string()),
            entry: std::path::PathBuf::from("src/main.flux"),
            path: std::path::PathBuf::from("flux.toml"),
            assets: None,
            dependencies: std::collections::BTreeMap::new(),
            constants: std::collections::BTreeMap::new(),
            translations: std::collections::BTreeMap::new(),
            native: crate::project::NativePackageConfig::default(),
            platform: crate::project::PlatformPackageConfig::default(),
            android: crate::project::AndroidPackageConfig {
                application_id: "app.flux.example".to_string(),
                version_code: 42,
                min_sdk: 23,
                target_sdk: 36,
                permissions: vec!["android.permission.CAMERA".to_string()],
                deep_links: vec![],
                keystore: None,
                key_alias: None,
            },
            workspace_members: Vec::new(),
        };

        let plain = android_manifest_xml(
            &manifest,
            BuildMode::Release,
            "int main(void) { return 0; }",
        );
        assert!(plain.contains("android:versionCode=\"42\""));
        assert!(plain.contains("android:targetSdkVersion=\"36\""));
        assert!(plain.contains("android.permission.CAMERA"));
        assert!(!plain.contains("android.permission.VIBRATE"));
        assert!(!plain.contains("android.permission.RECORD_AUDIO"));
        assert!(!plain.contains("android.permission.POST_NOTIFICATIONS"));
        assert!(plain.contains("android:hasCode=\"false\""));
        assert!(plain.contains("android:name=\"android.app.NativeActivity\""));
        assert!(plain.contains("android:enableOnBackInvokedCallback=\"true\""));
        assert!(!plain.contains("FluxJobService"));

        let generated_jobs = android_manifest_xml(
            &manifest,
            BuildMode::Release,
            "static bool flux__android_schedule_background_job(int64_t job_id, int64_t delay_ms);",
        );
        assert!(generated_jobs.contains("android:hasCode=\"true\""));
        assert!(generated_jobs.contains("android:name=\"android.app.NativeActivity\""));
        assert!(generated_jobs.contains("android:name=\"app.flux.runtime.FluxJobService\""));
        assert!(generated_jobs.contains("android.permission.BIND_JOB_SERVICE"));
        assert!(generated_jobs.contains("android:exported=\"false\""));
        let recording = android_manifest_xml(
            &manifest,
            BuildMode::Release,
            "static bool f(void) { return flux__android_start_microphone_recording(\"capture.m4a\"); }",
        );
        assert!(recording.contains("android.permission.RECORD_AUDIO"));
        assert!(!recording.contains("android.permission.VIBRATE"));

        let secure = android_manifest_xml(
            &manifest,
            BuildMode::Release,
            "static bool f(void) { return flux__android_secure_store(\"key\", \"value\"); }",
        );
        assert!(secure.contains("android:hasCode=\"true\""));
        assert!(secure.contains("android:name=\"android.app.NativeActivity\""));
        let secure_storage = android_secure_storage_java_source();
        assert!(secure_storage.contains("AndroidKeyStore"));
        assert!(secure_storage.contains("AES/GCM/NoPadding"));
        assert!(secure_storage.contains("getSharedPreferences(PREFS, Context.MODE_PRIVATE)"));
        assert!(secure_storage.contains("new GCMParameterSpec(128, iv)"));
        assert!(!secure_storage.contains("MethodChannel"));
        assert!(!secure_storage.contains("PluginRegistry"));

        let background_runner = android_background_runner_java_source();
        assert!(background_runner.contains("public static native void runJob(int jobId)"));
        assert!(background_runner.contains("System.loadLibrary(\"flux\")"));
        let job_service = android_job_service_java_source();
        assert!(job_service.contains("extends JobService"));
        assert!(job_service.contains("new JobInfo.Builder"));
        assert!(job_service.contains(".setMinimumLatency(delayMs)"));
        assert!(job_service.contains("FluxBackgroundRunner.runJob(params.getJobId())"));
        let work_manager_worker = android_work_manager_worker_java_source();
        assert!(work_manager_worker.contains("extends Worker"));
        assert!(work_manager_worker.contains("WorkerParameters params"));
        assert!(
            work_manager_worker.contains("new Data.Builder().putLong(JOB_ID_KEY, jobId).build()")
        );
        assert!(
            work_manager_worker
                .contains("new OneTimeWorkRequest.Builder(FluxWorkManagerWorker.class)")
        );
        assert!(
            work_manager_worker.contains(
                "enqueueUniqueWork(uniqueName(jobId), ExistingWorkPolicy.REPLACE, request)"
            )
        );
        assert!(work_manager_worker.contains("cancelUniqueWork(uniqueName(jobId))"));
        assert!(
            work_manager_worker
                .contains("WorkManager.initialize(context, new Configuration.Builder().build())")
        );
        assert!(work_manager_worker.contains("getInputData().getLong(JOB_ID_KEY, -1L)"));
        assert!(work_manager_worker.contains("FluxBackgroundRunner.runJob((int) jobId)"));
        assert!(work_manager_worker.contains("return Result.success()"));
        assert!(job_service.contains("JobScheduler.RESULT_SUCCESS"));
        assert!(!job_service.contains("MethodChannel"));

        let mut deep_link_manifest = manifest.clone();
        deep_link_manifest.android.deep_links = vec![
            "flux://open".to_string(),
            "https://example.com/app".to_string(),
        ];
        let generated_ui = android_manifest_xml(
            &deep_link_manifest,
            BuildMode::Release,
            "JNIEXPORT void JNICALL Java_app_flux_runtime_FluxActivity_nativeBuildUi(void);",
        );
        assert!(generated_ui.contains("android:hasCode=\"true\""));
        assert!(generated_ui.contains("android:name=\"app.flux.runtime.FluxActivity\""));
        assert!(generated_ui.contains("android:enableOnBackInvokedCallback=\"true\""));
        assert!(
            generated_ui
                .contains("android:configChanges=\"orientation|screenSize|smallestScreenSize")
        );
        assert!(!generated_ui.contains("android.app.lib_name"));
        assert!(generated_ui.contains("android:launchMode=\"singleTop\""));
        assert!(generated_ui.contains("android.intent.action.VIEW"));
        assert!(generated_ui.contains("android.intent.category.BROWSABLE"));
        assert!(generated_ui.contains("android:scheme=\"flux\" android:host=\"open\""));
        assert!(generated_ui.contains(
            "android:scheme=\"https\" android:host=\"example.com\" android:pathPrefix=\"/app\""
        ));
        let activity = android_activity_java_source("");
        assert!(activity.contains(
            "if (maxWidthChars >= 0) view.setMaxEms(maxWidthChars == 0 ? Integer.MAX_VALUE : maxWidthChars);"
        ));
        assert!(activity.contains("getAssets().open(assetSource)"));
        assert!(activity.contains("Drawable.createFromStream(input, assetSource)"));
        assert!(activity.contains("setAccessibilityActionLabels"));
        assert!(activity.contains("AccessibilityNodeInfo.AccessibilityAction.ACTION_CLICK"));
        assert!(activity.contains("AccessibilityNodeInfo.AccessibilityAction.ACTION_LONG_CLICK"));
        assert!(activity.contains("view.sendAccessibilityEvent(android.view.accessibility.AccessibilityEvent.TYPE_WINDOW_CONTENT_CHANGED)"));
        assert!(!activity.contains("nativeOnPickerResult"));
        assert!(!activity.contains("onBackPressed"));
        assert!(!activity.contains("KEYCODE_BACK"));
        assert!(!activity.contains("ACTION_OPEN_DOCUMENT"));
        assert!(!activity.contains("nativeOnFrame"));
        assert!(!activity.contains("fluxRequestFrame"));
        assert!(!activity.contains("nativeOnDialogConfirm"));
        assert!(!activity.contains("fluxShowConfirmDialog"));
        assert!(!activity.contains("nativeOnDialogChoose"));
        assert!(!activity.contains("fluxShowChooseDialog"));
        let dialog_activity = android_activity_java_source(
            "JNIEXPORT void JNICALL Java_app_flux_runtime_FluxActivity_nativeOnDialogConfirm(JNIEnv *env, jclass activity_class, jlong callback_pointer);\nJNIEXPORT void JNICALL Java_app_flux_runtime_FluxActivity_nativeOnDialogChoose(JNIEnv *env, jclass activity_class, jlong callback_pointer, jlong index);",
        );
        assert!(
            dialog_activity
                .contains("private static native void nativeOnDialogConfirm(long callback);")
        );
        assert!(dialog_activity.contains(
            "public void fluxShowConfirmDialog(String title, String message, String cancelLabel, String confirmLabel, long callback)"
        ));
        assert!(dialog_activity.contains(
            ".setPositiveButton(confirmLabel, (dialog, which) -> nativeOnDialogConfirm(callback))"
        ));
        assert!(dialog_activity.contains(
            "private static native void nativeOnDialogChoose(long callback, long index);"
        ));
        assert!(dialog_activity.contains(
            "public void fluxShowChooseDialog(String title, String message, String[] options, String cancelLabel, long callback)"
        ));
        assert!(dialog_activity.contains(
            ".setItems(options, (dialog, which) -> nativeOnDialogChoose(callback, which))"
        ));
        assert!(!dialog_activity.contains("__FLUX_DIALOG_"));
        let frame_activity = android_activity_java_source(
            "JNIEXPORT void JNICALL Java_app_flux_runtime_FluxActivity_nativeOnFrame(JNIEnv *env, jclass activity_class, jlong callback_pointer);",
        );
        assert!(
            frame_activity.contains("private static native void nativeOnFrame(long callback);")
        );
        assert!(frame_activity.contains("public void fluxRequestFrame(long callback)"));
        assert!(frame_activity.contains("root.postOnAnimation(() -> nativeOnFrame(callback));"));
        assert!(!frame_activity.contains("nativeOnTimelineFrame"));
        assert!(!frame_activity.contains("fluxStartTimeline"));
        assert!(!frame_activity.contains("__FLUX_FRAME_"));
        let timeline_activity = android_activity_java_source(
            "JNIEXPORT void JNICALL Java_app_flux_runtime_FluxActivity_nativeOnTimelineFrame(JNIEnv *env, jclass activity_class, jlong callback_pointer, jlong progress);",
        );
        assert!(timeline_activity.contains(
            "private static native void nativeOnTimelineFrame(long callback, long progress);"
        ));
        assert!(
            timeline_activity
                .contains("public void fluxStartTimeline(long durationMs, long callback)")
        );
        assert!(timeline_activity.contains("root.postOnAnimation(new Runnable()"));
        assert!(timeline_activity.contains("nativeOnTimelineFrame(callback, progress);"));
        assert!(timeline_activity.contains("if (progress < 1000L) root.postOnAnimation(this);"));
        assert!(!timeline_activity.contains("nativeOnFrame(long callback)"));
        assert!(!timeline_activity.contains("__FLUX_FRAME_"));
        let picker_activity = android_activity_java_source(
            "JNIEXPORT void JNICALL Java_app_flux_runtime_FluxActivity_nativeOnPickerResult(JNIEnv *env, jobject activity, jint kind, jstring uri);",
        );
        assert!(
            picker_activity
                .contains("private native void nativeOnPickerResult(int kind, String uri);")
        );
        assert!(picker_activity.contains("Intent.ACTION_OPEN_DOCUMENT"));
        assert!(picker_activity.contains("Intent.ACTION_OPEN_DOCUMENT_TREE"));
        assert!(picker_activity.contains("Intent.EXTRA_MIME_TYPES"));
        assert!(picker_activity.contains("startActivityForResult"));
        assert!(picker_activity.contains("takePersistableUriPermission"));
        assert!(picker_activity.contains("protected void onActivityResult"));
        assert!(!picker_activity.contains("__FLUX_PICKER_"));
        let camera_activity = android_activity_java_source(
            "JNIEXPORT void JNICALL Java_app_flux_runtime_FluxActivity_nativeOnCameraResult(JNIEnv *env, jobject activity, jstring uri);",
        );
        assert!(camera_activity.contains("private native void nativeOnCameraResult(String uri);"));
        assert!(camera_activity.contains("public boolean fluxCaptureImage()"));
        assert!(camera_activity.contains("MediaStore.ACTION_IMAGE_CAPTURE"));
        assert!(camera_activity.contains("MediaStore.EXTRA_OUTPUT"));
        assert!(camera_activity.contains("fluxPendingCameraUri"));
        assert!(camera_activity.contains("nativeOnCameraResult(selectedUri);"));
        assert!(camera_activity.contains("protected void onActivityResult"));
        assert!(!camera_activity.contains("FLUX_PICK_FILE"));
        assert!(!camera_activity.contains("fluxPickFile"));
        assert!(activity.contains("extends Activity implements View.OnClickListener, CompoundButton.OnCheckedChangeListener"));
        assert!(
            activity.contains("View.OnHoverListener, View.OnLongClickListener, View.OnKeyListener, View.OnTouchListener, View.OnDragListener")
        );
        assert!(!activity.contains("extends NativeActivity"));
        assert!(activity.contains("System.loadLibrary(\"flux\");"));
        assert!(activity.contains("private native int nativeThemeMode();"));
        assert!(activity.contains("private native String nativeThemeColor(String token);"));
        assert!(activity.contains("view.setContentDescription"));
        assert!(activity.contains("setAccessibilityValue(View view, String value)"));
        assert!(activity.contains("Build.VERSION.SDK_INT >= 30"));
        assert!(activity.contains("view.setStateDescription(value)"));
        assert!(activity.contains("setAccessibilityRole(View view, String role)"));
        assert!(activity.contains("info.setClassName(className)"));
        assert!(activity.contains("info.setHeading(\"heading\".equals(role))"));
        assert!(activity.contains(
            "private static native void nativeOnAccessibilityAction(int viewId, int actionIndex);"
        ));
        assert!(activity.contains("setAccessibilityCustomActions(View view, String[] labels)"));
        assert!(activity.contains("0x02000000 + index"));
        assert!(activity.contains("nativeOnAccessibilityAction(host.getId(), index)"));
        assert!(activity.contains("String custom = nativeThemeColor(value);"));
        assert!(activity.contains("private native void nativeCreate(String restoredState);"));
        assert!(activity.contains("private native void nativeBuildUi();"));
        assert!(activity.contains("private native String nativeSaveState();"));
        assert!(activity.contains("private native void nativeOpenUrl(String url);"));
        assert!(activity.contains("dispatchFluxUrl(getIntent());"));
        assert!(activity.contains("protected void onNewIntent(Intent intent)"));
        assert!(activity.contains("fluxThemeMode = nativeThemeMode();"));
        assert!(activity.contains("Configuration.UI_MODE_NIGHT_MASK"));
        assert!(activity.contains("Theme_DeviceDefault_NoActionBar"));
        assert!(activity.contains("Theme_DeviceDefault_Light_NoActionBar"));
        assert!(activity.contains("if (fluxThemeMode == 0) applyFluxTheme();"));
        assert!(activity.contains("nativeCreate(restoredState);"));
        assert!(activity.contains("nativeConfigurationChanged();"));
        assert!(activity.contains("nativeDestroy();"));
        assert!(activity.contains("private static native void nativeOnClick(int viewId);"));
        assert!(activity.contains("private static native void nativeOnTap(int viewId);"));
        assert!(activity.contains("private static native void nativeOnDoubleTap(int viewId);"));
        assert!(
            activity.contains("private static native void nativeOnKey(int viewId, String key);")
        );
        assert!(activity.contains("return \"ArrowLeft\";"));
        assert!(activity.contains("nativeOnKey(view.getId(), fluxKeyName(keyCode, event));"));
        assert!(activity.contains("private static native void nativeOnLongPress(int viewId);"));
        assert!(activity.contains("private static native void nativeOnContextMenu(int viewId);"));
        assert!(
            activity.contains("private static native void nativeOnContextMenuSelect(int viewId);")
        );
        assert!(activity.contains(
            "private static native void nativeOnContextMenuItemSelect(int viewId, int itemIndex);"
        ));
        assert!(
            activity.contains(
                "private final Map<Integer, String> contextMenuLabels = new HashMap<>();"
            )
        );
        assert!(
            activity.contains(
                "private final Map<Integer, String[]> contextMenuItems = new HashMap<>();"
            )
        );
        assert!(
            activity.contains("private final Set<Integer> contextMenuViewIds = new HashSet<>();")
        );
        assert!(
            activity.contains("private final Map<Integer, String> dragTexts = new HashMap<>();")
        );
        assert!(activity.contains("setContextMenuLabel(View view, String label)"));
        assert!(activity.contains("setContextMenuItems(View view, String[] labels)"));
        assert!(activity.contains("setContextMenuEnabled(View view, boolean enabled)"));
        assert!(activity.contains("private boolean showContextMenu(View view)"));
        assert!(activity.contains("nativeOnContextMenuItemSelect(viewId, item.getItemId());"));
        assert!(activity.contains("setDragText(View view, String text)"));
        assert!(activity.contains("new android.widget.PopupMenu(this, view)"));
        assert!(activity.contains("nativeOnContextMenuSelect(viewId);"));
        assert!(activity.contains("event.getKeyCode() == KeyEvent.KEYCODE_MENU"));
        assert!(
            activity
                .contains("event.getKeyCode() == KeyEvent.KEYCODE_F10 && event.isShiftPressed()")
        );
        assert!(activity.contains("contextMenuViewIds.contains(focused.getId())"));
        assert!(activity.contains("showContextMenu(focused);"));
        assert!(
            activity.contains("private static native void nativeOnDrop(int viewId, String text);")
        );
        assert!(activity.contains("ClipData.newPlainText(\"Flux\", dragText)"));
        assert!(activity.contains("view.startDragAndDrop(data, shadow, null, 0)"));
        assert!(activity.contains("public boolean onDrag(View view, DragEvent event)"));
        assert!(activity.contains("nativeOnDrop(view.getId(), text.toString());"));
        assert!(activity.contains(
            "private static native void nativeOnDrag(int viewId, long offsetX, long offsetY);"
        ));
        assert!(activity.contains(
            "private static native void nativeOnSwipe(int viewId, long velocityX, long velocityY);"
        ));
        assert!(
            activity.contains(
                "private static native void nativeOnScale(int viewId, long scalePercent);"
            )
        );
        assert!(activity.contains("nativeOnClick(viewId);"));
        assert!(!activity.contains("MethodChannel"));
        assert!(!activity.contains("PluginRegistry"));
        assert!(activity.contains("nativeOnTap(viewId);"));
        assert!(activity.contains("ViewConfiguration.getDoubleTapTimeout()"));
        assert!(activity.contains("nativeOnDoubleTap(viewId);"));
        assert!(activity.contains("nativeOnLongPress(viewId);"));
        assert!(activity.contains("nativeOnContextMenu(viewId);"));
        assert!(
            activity.contains("private final Map<Integer, float[]> dragStarts = new HashMap<>();")
        );
        assert!(activity.contains("nativeOnDrag(viewId, offsetX, offsetY);"));
        assert!(activity.contains("Math.round((event.getX() - start[0]) / density)"));
        assert!(activity.contains(
            "private final Map<Integer, VelocityTracker> swipeTrackers = new HashMap<>();"
        ));
        assert!(activity.contains("tracker.computeCurrentVelocity(1000);"));
        assert!(activity.contains("config.getScaledTouchSlop()"));
        assert!(activity.contains("config.getScaledMinimumFlingVelocity()"));
        assert!(activity.contains("nativeOnSwipe(viewId, velocityX, velocityY);"));
        assert!(
            activity.contains("private final Map<Integer, Float> scaleStarts = new HashMap<>();")
        );
        assert!(activity.contains("Math.hypot(dx, dy)"));
        assert!(activity.contains("nativeOnScale(viewId, scalePercent);"));
        assert!(
            activity
                .contains("private final Map<String, Integer> shortcutViewIds = new HashMap<>();")
        );
        assert!(
            activity.contains("private final Set<String> shortcutTapActions = new HashSet<>();")
        );
        assert!(
            activity.contains("private final Set<String> shortcutFocusedOnly = new HashSet<>();")
        );
        assert!(activity.contains(
            "public void registerShortcut(View view, String shortcut, boolean tapAction, boolean focusedOnly)"
        ));
        assert!(activity.contains("public boolean dispatchKeyEvent(KeyEvent event)"));
        assert!(activity.contains("if (event.isCtrlPressed()) shortcut.append(\"Ctrl+\");"));
        assert!(activity.contains(
            "if (shortcutFocusedOnly.contains(shortcut) && (focused == null || focused.getId() != viewId))"
        ));
        assert!(
            activity.contains("if (shortcutTapActions.contains(shortcut)) nativeOnTap(viewId);")
        );
        assert!(activity.contains("else nativeOnClick(viewId);"));
        assert!(
            activity.contains(
                "private static native void nativeOnChecked(int viewId, boolean checked);"
            )
        );
        assert!(
            activity.contains(
                "private static native void nativeOnTextChanged(int viewId, String text);"
            )
        );
        assert!(
            activity
                .contains("private static native void nativeOnSubmit(int viewId, String text);")
        );
        assert!(activity.contains("public static final class FluxEditText extends EditText"));
        assert!(
            activity.contains(
                "public void restoreTextInput(EditText view, int viewId, String fallback)"
            )
        );
        assert!(
            activity.contains(
                "public void setInputTypePreservingSelection(EditText view, int inputType)"
            )
        );
        assert!(activity.contains("private final Map<Integer, KeyListener> editableKeyListeners"));
        assert!(activity.contains(
            "public void configureTextInput(EditText view, int inputType, boolean multiline, boolean readOnly)"
        ));
        assert!(activity.contains("if (readOnly) {"));
        assert!(activity.contains("view.setKeyListener(null);"));
        assert!(activity.contains(
            "public void updateTextInputSubmit(EditText view, boolean onSubmit, boolean multiline, boolean submitOnEnter)"
        ));
        assert!(activity.contains("view.setOnEditorActionListener(null);"));
        assert!(activity.contains("int start = view.getSelectionStart();"));
        assert!(activity.contains("view.setSelection(restoredStart, restoredEnd);"));
        assert!(activity.contains("selectionStarts"));
        assert!(activity.contains("rememberSelection"));
        assert!(activity.contains("restoringFocus"));
        assert!(activity.contains("restoringCheckedState"));
        assert!(
            activity
                .contains("public void setCheckedSilently(CompoundButton button, boolean checked)")
        );
        assert!(activity.contains("if (!restoringCheckedState) nativeOnChecked"));
        assert!(activity.contains("view.findViewById(previousFocusId)"));
        assert!(activity.contains("replacement.requestFocus()"));
        assert!(activity.contains("composingStarts"));
        assert!(activity.contains("BaseInputConnection.getComposingSpanStart"));
        assert!(activity.contains("setComposingRegion"));
        assert!(activity.contains("private final class FluxStyleDrawable extends Drawable"));
        assert!(activity.contains("new DashPathEffect"));
        assert!(activity.contains("private Path roundedPath(RectF rect, float inset)"));
        assert!(activity.contains("drawRoundedStroke"));
        assert!(activity.contains("drawBorderSide"));
        assert!(activity.contains("void populateOutline(Outline outline)"));
        assert!(activity.contains("outline.setPath(path)"));
        assert!(activity.contains("outline.setConvexPath(path)"));
        assert!(activity.contains("private final ViewOutlineProvider fluxShapeOutlineProvider"));
        assert!(activity.contains("public void styleViewClip(View view, boolean clip)"));
        assert!(activity.contains("view.setClipToOutline(clip);"));
        assert!(activity.contains("public void styleView("));
        assert!(activity.contains("public void refreshButtonPrimary(Button view, boolean primary, boolean explicitBackground)"));
        assert!(activity.contains("if (drawable instanceof FluxStyleDrawable)"));
        assert!(activity.contains("if (!explicitBackground)"));
        assert!(activity.contains("String borderTop"));
        assert!(activity.contains("String shadowColor"));
        assert!(activity.contains("void setBorderWidths(int top, int end, int bottom, int start)"));
        assert!(activity.contains(
            "public void styleViewBorderWidths(View view, int top, int end, int bottom, int start)"
        ));
        assert!(activity.contains("void setBorderStyle(String style)"));
        assert!(activity.contains("public void styleViewBorderStyle(View view, String style)"));
        assert!(
            activity
                .contains("void setShadow(String color, float blur, float offsetX, float offsetY)")
        );
        assert!(activity.contains(
            "public void styleViewShadow(View view, String color, float blur, float offsetX, float offsetY)"
        ));
        assert!(activity.contains("view.setElevation(drawable.shadowElevation());"));
        assert!(activity.contains("view.setOutlineAmbientShadowColor(drawable.shadowColor);"));
        assert!(activity.contains("view.setOutlineSpotShadowColor(drawable.shadowColor);"));
        assert!(!activity.contains("paint.setShadowLayer"));
        assert!(!activity.contains("view.setLayerType(View.LAYER_TYPE_SOFTWARE, null);"));
        assert!(activity.contains("view.setBackgroundTintList(null);"));
        assert!(activity.contains("public void styleRoot(View view)"));
        assert!(activity.contains("public void stylePresentationState(View view, String status)"));
        assert!(activity.contains("\"loading\".equals(status)"));
        assert!(activity.contains("\"empty\".equals(status)"));
        assert!(activity.contains("\"error\".equals(status)"));
        assert!(activity.contains("view.setAlpha(0.68f);"));
        assert!(activity.contains("parseFluxColor(\"textMuted\")"));
        assert!(activity.contains("case \"surface\":"));
        assert!(activity.contains("case \"accent\":"));
        assert!(activity.contains("case \"textMuted\":"));
        assert!(activity.contains("case \"transparent\": return 0x00000000;"));
        assert!(activity.contains(
            "UiModeManager manager = (UiModeManager) getSystemService(UI_MODE_SERVICE);"
        ));
        assert!(activity.contains("manager.getContrast()"));
        assert!(activity.contains("custom == null && isFluxHighContrast()"));
        assert!(activity.contains("if (Float.compare(nextContrast, fluxContrast) != 0)"));
        assert!(activity.contains("private void applyFluxTextLocales(TextView view)"));
        assert!(
            activity
                .contains("view.setTextLocales(getResources().getConfiguration().getLocales())")
        );
        assert!(activity.contains(
            "((EditText)view).setImeHintLocales(getResources().getConfiguration().getLocales())"
        ));
        assert!(activity.contains("view.setTextLocale(Locale.getDefault())"));
        assert!(activity.contains("public void styleButton(Button view, boolean primary)"));
        assert!(activity.contains("applyFluxTextLocales(view);"));
        assert!(activity.contains("view.setAllCaps(false);"));
        assert!(activity.contains("-android.R.attr.state_enabled"));
        assert!(activity.contains("android.R.attr.state_pressed"));
        assert!(
            activity.contains("public void styleTextInput(EditText view, String validationState)")
        );
        assert!(activity.contains("\"error\".equals(validationState)"));
        assert!(activity.contains("public void setTextInputValidationMessage(EditText view, String validationState, String message)"));
        assert!(activity.contains("view.setError(message, null);"));
        assert!(activity.contains("parseFluxColor(\"danger\")"));
        assert!(activity.contains("parseFluxColor(\"success\")"));
        assert!(activity.contains("parseFluxColor(\"warning\")"));
        assert!(activity.contains("android.R.attr.state_focused"));
        assert!(activity.contains("if (size > 0) view.setTextSize(size);"));
        assert!(
            activity
                .contains("flags &= ~(Paint.UNDERLINE_TEXT_FLAG | Paint.STRIKE_THRU_TEXT_FLAG);")
        );
        assert!(
            !activity.contains("COMPLEX_UNIT_PX"),
            "generated Android typography must keep TextView's scaled-pixel semantics so user font scaling remains active"
        );
        assert!(activity.contains("public void styleCheckable(CompoundButton view)"));
        assert!(activity.contains("android.R.attr.state_checked"));
        assert!(activity.contains("public void setTooltip(View view, String text)"));
        assert!(
            activity.contains(
                "public void setAccessibility(View view, String label, String description)"
            )
        );
        assert!(activity.contains("public void setAccessibilityHidden(View view, boolean hidden)"));
        assert!(activity.contains("View.IMPORTANT_FOR_ACCESSIBILITY_NO_HIDE_DESCENDANTS"));
        assert!(activity.contains(
            "public void wireTextInput(EditText view, boolean onChange, boolean onSubmit, boolean multiline, boolean submitOnEnter)"
        ));
        assert!(activity.contains("EditorInfo.IME_FLAG_NO_ENTER_ACTION"));
        assert!(activity.contains("nativeBuildUi();"));

        let vibrating = android_manifest_xml(
            &manifest,
            BuildMode::Release,
            "static void f(void) { flux__android_vibrate(25); }",
        );
        assert!(vibrating.contains("android.permission.VIBRATE"));
        assert!(!vibrating.contains("android.permission.POST_NOTIFICATIONS"));

        for source in [
            "static void f(void) { flux__android_notify(\"c\", 1, \"t\", \"b\"); }",
            "static void f(void) { flux__android_notify_url_action(\"c\", 1, \"t\", \"b\", \"open\", \"https://example.com\"); }",
            "static bool f(void) { return flux__android_notification_permission_granted(); }",
            "static void f(void) { flux__android_request_notification_permission(); }",
        ] {
            let notifying = android_manifest_xml(&manifest, BuildMode::Release, source);
            assert!(notifying.contains("android.permission.POST_NOTIFICATIONS"));
        }
    }

    #[test]
    fn android_runtime_abi_names_map_to_supported_build_abis() {
        assert_eq!(
            android_abi_from_runtime("arm64-v8a\n"),
            Some(AndroidAbi::Arm64V8a)
        );
        assert_eq!(android_abi_from_runtime("x86_64"), Some(AndroidAbi::X86_64));
        assert_eq!(
            android_abi_from_runtime("armeabi-v7a"),
            Some(AndroidAbi::ArmeabiV7a)
        );
        assert_eq!(android_abi_from_runtime("x86"), None);
    }

    #[test]
    fn android_run_target_matches_built_abi_across_adb_and_waydroid() {
        let arm_phone = AdbDevice {
            serial: "phone".to_string(),
            status: "device".to_string(),
            description: String::new(),
        };
        let x86_emulator = AdbDevice {
            serial: "emulator".to_string(),
            status: "device".to_string(),
            description: String::new(),
        };

        let target = select_android_run_target(
            AndroidAbi::X86_64,
            &[(arm_phone, Some(AndroidAbi::Arm64V8a))],
            true,
            Some(AndroidAbi::X86_64),
            None,
        )
        .expect("x86_64 artifact should prefer matching Waydroid over arm64 adb");
        assert_eq!(target, AndroidRunTarget::Waydroid);

        let target = select_android_run_target(
            AndroidAbi::X86_64,
            &[(x86_emulator, Some(AndroidAbi::X86_64))],
            true,
            Some(AndroidAbi::X86_64),
            None,
        )
        .expect("matching adb device should remain the first runtime choice");
        assert_eq!(target, AndroidRunTarget::Adb("emulator".to_string()));

        let mismatch = select_android_run_target(
            AndroidAbi::X86_64,
            &[(
                (AdbDevice {
                    serial: "phone".to_string(),
                    status: "device".to_string(),
                    description: String::new(),
                }),
                Some(AndroidAbi::Arm64V8a),
            )],
            false,
            None,
            None,
        )
        .expect_err("known ABI mismatch should fail before adb install");
        assert!(mismatch.contains("does not match an available runtime"));
        assert!(mismatch.contains("phone (arm64-v8a)"));

        let phone = AdbDevice {
            serial: "phone".to_string(),
            status: "device".to_string(),
            description: String::new(),
        };
        let other = AdbDevice {
            serial: "other".to_string(),
            status: "device".to_string(),
            description: String::new(),
        };
        let explicit = select_android_run_target(
            AndroidAbi::Arm64V8a,
            &[
                (phone, Some(AndroidAbi::Arm64V8a)),
                (other, Some(AndroidAbi::Arm64V8a)),
            ],
            true,
            Some(AndroidAbi::X86_64),
            Some("other"),
        )
        .expect("explicit serial should disambiguate matching adb devices");
        assert_eq!(explicit, AndroidRunTarget::Adb("other".to_string()));

        let explicit_waydroid = select_android_run_target(
            AndroidAbi::X86_64,
            &[],
            true,
            Some(AndroidAbi::X86_64),
            Some("waydroid"),
        )
        .expect("explicit Waydroid selection should be supported");
        assert_eq!(explicit_waydroid, AndroidRunTarget::Waydroid);

        let explicit_mismatch = select_android_run_target(
            AndroidAbi::X86_64,
            &[(
                AdbDevice {
                    serial: "phone".to_string(),
                    status: "device".to_string(),
                    description: String::new(),
                },
                Some(AndroidAbi::Arm64V8a),
            )],
            false,
            None,
            Some("phone"),
        )
        .expect_err("explicit device ABI mismatch should fail before install");
        assert!(explicit_mismatch.contains("requested adb device phone ABI arm64-v8a"));
    }

    #[test]
    fn waydroid_status_requires_running_session_and_container() {
        assert!(waydroid_status_is_running(
            "Session: RUNNING\nContainer: RUNNING\nVendor type: MAINLINE\n"
        ));
        assert!(!waydroid_status_is_running(
            "Session: STOPPED\nContainer: RUNNING\n"
        ));
        assert!(!waydroid_status_is_running(
            "Session: RUNNING\nContainer: STOPPED\n"
        ));
    }

    #[test]
    fn adb_device_parser_preserves_connection_state_and_details() {
        let devices = parse_adb_devices(
            "List of devices attached\nemulator-5554 device product:sdk model:Pixel transport_id:1\nphone offline usb:1-1\nunauth unauthorized usb:2-1\n\n",
        );
        assert_eq!(
            devices,
            vec![
                AdbDevice {
                    serial: "emulator-5554".to_string(),
                    status: "device".to_string(),
                    description: "product:sdk model:Pixel transport_id:1".to_string(),
                },
                AdbDevice {
                    serial: "phone".to_string(),
                    status: "offline".to_string(),
                    description: "usb:1-1".to_string(),
                },
                AdbDevice {
                    serial: "unauth".to_string(),
                    status: "unauthorized".to_string(),
                    description: "usb:2-1".to_string(),
                },
            ]
        );
    }

    #[test]
    fn linux_desktop_entry_declares_uri_and_mime_handlers() {
        let entry = linux_desktop_entry(
            "flux-demo",
            &["flux".to_string(), "web+flux".to_string()],
            &["text/plain".to_string()],
        );
        assert!(entry.contains("Exec=flux-demo %U"));
        assert!(entry.contains("x-scheme-handler/flux;"));
        assert!(entry.contains("x-scheme-handler/web+flux;"));
        assert!(entry.contains("text/plain;"));
    }
}
