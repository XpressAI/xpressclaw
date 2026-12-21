use std::collections::HashSet;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

/// Return a path for native external tools and user-facing API fields.
///
/// Windows `canonicalize()` returns verbatim paths such as `\\?\C:\...` and
/// `\\?\UNC\server\share\...`. Those paths are useful for filesystem
/// containment checks, but tools including Git and Docker Desktop do not
/// consistently accept them as command-line arguments.
pub fn path_for_external_tool(path: &Path) -> PathBuf {
    // Recognized verbatim prefixes are unambiguous, so perform the conversion
    // on every host. This lets Linux and macOS exercise both the conversion
    // and its external-tool call sites without requiring a Windows runner.
    let Some(path) = path.to_str() else {
        return path.to_path_buf();
    };
    if let Some(unc) = path.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{unc}"));
    }
    match path.strip_prefix(r"\\?\") {
        Some(drive_path)
            if drive_path.as_bytes().get(1) == Some(&b':')
                && drive_path
                    .as_bytes()
                    .get(2)
                    .is_some_and(|separator| matches!(separator, b'\\' | b'/')) =>
        {
            PathBuf::from(drive_path)
        }
        _ => PathBuf::from(path),
    }
}

/// Return directories to search for host CLI executables.
///
/// GUI launches (such as the macOS/Windows desktop app) often inherit a
/// minimal `PATH` without interactive shell init additions like
/// `~/.opencode/bin`, `~/.local/bin`, or version-manager shims, so standard
/// user, harness, and package-manager locations are appended after `PATH`.
pub fn host_executable_search_directories() -> Vec<PathBuf> {
    let path_var = std::env::var_os("PATH");
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from);
    let opencode_install_dir = non_empty_env_path("OPENCODE_INSTALL_DIR");
    let muse_install_dir = non_empty_env_path("MUSE_INSTALL_DIR");
    let xdg_bin_dir = non_empty_env_path("XDG_BIN_DIR");
    let pnpm_home = non_empty_env_path("PNPM_HOME");
    let app_data = non_empty_env_path("APPDATA");
    let local_app_data = non_empty_env_path("LOCALAPPDATA");
    host_executable_search_directories_for(&HostSearchEnv {
        path_var: path_var.as_deref(),
        home: home.as_deref(),
        opencode_install_dir: opencode_install_dir.as_deref(),
        muse_install_dir: muse_install_dir.as_deref(),
        xdg_bin_dir: xdg_bin_dir.as_deref(),
        pnpm_home: pnpm_home.as_deref(),
        app_data: app_data.as_deref(),
        local_app_data: local_app_data.as_deref(),
    })
}

/// Find the first matching host executable from `names` across `PATH` and
/// standard user install locations. Never executes the binary.
pub fn find_first_host_executable(names: &[&str]) -> Option<PathBuf> {
    let directories = host_executable_search_directories();
    find_first_executable_in_directories(names, &directories)
}

/// Find a host executable by name across `PATH` and standard user install
/// locations. Never executes the binary.
pub fn find_host_executable(name: &str) -> Option<PathBuf> {
    let directories = host_executable_search_directories();
    find_executable_in_directories(name, &directories)
}

#[derive(Default)]
struct HostSearchEnv<'a> {
    path_var: Option<&'a OsStr>,
    home: Option<&'a Path>,
    opencode_install_dir: Option<&'a Path>,
    muse_install_dir: Option<&'a Path>,
    xdg_bin_dir: Option<&'a Path>,
    pnpm_home: Option<&'a Path>,
    app_data: Option<&'a Path>,
    local_app_data: Option<&'a Path>,
}

fn non_empty_env_path(key: &str) -> Option<PathBuf> {
    std::env::var_os(key)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn host_executable_search_directories_for(env: &HostSearchEnv<'_>) -> Vec<PathBuf> {
    let mut directories = env
        .path_var
        .map(|path| std::env::split_paths(path).collect::<Vec<_>>())
        .unwrap_or_default();

    for explicit_dir in [
        env.opencode_install_dir,
        env.muse_install_dir,
        env.xdg_bin_dir,
        env.pnpm_home,
    ]
    .into_iter()
    .flatten()
    {
        if !explicit_dir.as_os_str().is_empty() {
            directories.push(explicit_dir.to_path_buf());
        }
    }

    if let Some(home) = env.home {
        directories.extend(
            [
                ".local/bin",
                "bin",
                ".opencode/bin",
                ".grok/bin",
                ".claude/local",
                ".antigravity/antigravity/bin",
                ".gemini/antigravity-cli/bin",
                ".npm-global/bin",
                ".bun/bin",
                ".cargo/bin",
                ".volta/bin",
                ".yarn/bin",
                ".local/share/pnpm",
                ".local/share/mise/shims",
                ".local/share/fnm/aliases/default/bin",
                ".asdf/shims",
            ]
            .map(|path| home.join(path)),
        );
        #[cfg(target_os = "macos")]
        directories.extend(
            [
                "Library/pnpm",
                "Library/Application Support/fnm/aliases/default/bin",
            ]
            .map(|path| home.join(path)),
        );
        #[cfg(windows)]
        directories.push(home.join("scoop/shims"));

        let nvm_versions = home.join(".nvm/versions/node");
        if let Ok(versions) = std::fs::read_dir(nvm_versions) {
            let mut nvm_bins = versions
                .filter_map(|version| version.ok())
                .map(|version| version.path().join("bin"))
                .filter(|path| path.is_dir())
                .collect::<Vec<_>>();
            nvm_bins.sort();
            nvm_bins.reverse();
            directories.extend(nvm_bins);
        }
    }

    #[cfg(unix)]
    {
        directories.extend([
            PathBuf::from("/usr/local/bin"),
            PathBuf::from("/opt/homebrew/bin"),
            PathBuf::from("/home/linuxbrew/.linuxbrew/bin"),
            PathBuf::from("/snap/bin"),
        ]);
    }

    #[cfg(windows)]
    {
        if let Some(app_data) = env.app_data {
            directories.push(app_data.join("npm"));
            directories.push(app_data.join("fnm/aliases/default"));
        }
        if let Some(local_app_data) = env.local_app_data {
            directories.extend(
                [
                    "Programs",
                    "agy/bin",
                    "cursor-agent",
                    "qwen-code/bin",
                    "pnpm",
                    "mise/shims",
                ]
                .map(|path| local_app_data.join(path)),
            );
        }
    }

    #[cfg(not(windows))]
    {
        let _ = (env.app_data, env.local_app_data);
    }

    let mut seen = HashSet::new();
    directories.retain(|path| !path.as_os_str().is_empty() && seen.insert(path.clone()));
    directories
}

fn find_first_executable_in_directories(
    names: &[&str],
    directories: &[PathBuf],
) -> Option<PathBuf> {
    names
        .iter()
        .find_map(|name| find_executable_in_directories(name, directories))
}

fn find_executable_in_directories(name: &str, directories: &[PathBuf]) -> Option<PathBuf> {
    let direct = PathBuf::from(name);
    if direct.components().count() > 1 && executable_file(&direct) {
        return Some(direct);
    }
    for directory in directories {
        #[cfg(windows)]
        {
            let extensions = std::env::var_os("PATHEXT")
                .map(|value| value.to_string_lossy().into_owned())
                .unwrap_or_else(|| ".COM;.EXE;.BAT;.CMD".to_string());
            for extension in extensions
                .split(';')
                .filter(|extension| !extension.is_empty())
            {
                let candidate = directory.join(format!("{name}{extension}"));
                if executable_file(&candidate) {
                    return Some(candidate);
                }
            }
        }
        let candidate = directory.join(name);
        if executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn executable_file(path: &Path) -> bool {
    let Ok(metadata) = path.metadata() else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_executable(path: &Path) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(path).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(path, perms).unwrap();
        }
    }

    #[test]
    fn windows_drive_verbatim_paths_are_safe_for_external_tools_on_every_host() {
        assert_eq!(
            path_for_external_tool(Path::new(r"\\?\C:\workspace\project\.git")),
            PathBuf::from(r"C:\workspace\project\.git")
        );
        assert_eq!(
            path_for_external_tool(Path::new(r"\\?\d:/workspace/project/.git")),
            PathBuf::from(r"d:/workspace/project/.git")
        );
    }

    #[test]
    fn windows_unc_verbatim_paths_are_safe_for_external_tools_on_every_host() {
        assert_eq!(
            path_for_external_tool(Path::new(r"\\?\UNC\server\share\project\.git")),
            PathBuf::from(r"\\server\share\project\.git")
        );
    }

    #[test]
    fn external_tool_paths_preserve_non_verbatim_inputs() {
        for path in [
            Path::new(r"C:\workspace\project"),
            Path::new(r"\\server\share\project"),
            Path::new("/workspace/project"),
            Path::new(r"\\?\Volume{01234567-89ab-cdef-0123-456789abcdef}\project"),
        ] {
            assert_eq!(path_for_external_tool(path), path);
        }
    }

    #[test]
    fn finds_opencode_and_opencode2_in_dot_opencode_bin_without_path() {
        let home = tempfile::tempdir().unwrap();
        let opencode_dir = home.path().join(".opencode/bin");
        let opencode_bin = opencode_dir.join("opencode");
        let opencode2_bin = opencode_dir.join("opencode2");
        write_executable(&opencode2_bin);

        let dirs = host_executable_search_directories_for(&HostSearchEnv {
            home: Some(home.path()),
            ..Default::default()
        });
        assert!(dirs.contains(&opencode_dir));

        // Finds opencode2 when only the v2 alias is present.
        assert_eq!(
            find_first_executable_in_directories(&["opencode", "opencode2"], &dirs),
            Some(opencode2_bin)
        );

        // Prefers opencode when both exist.
        write_executable(&opencode_bin);
        assert_eq!(
            find_first_executable_in_directories(&["opencode", "opencode2"], &dirs),
            Some(opencode_bin)
        );
    }

    #[test]
    fn finds_other_harnesses_in_dedicated_and_version_manager_dirs_without_path() {
        let home = tempfile::tempdir().unwrap();
        let grok_bin = home.path().join(".grok/bin/grok");
        let claude_bin = home.path().join(".claude/local/claude");
        let agy_bin = home.path().join(".gemini/antigravity-cli/bin/agy");
        let mise_codex = home.path().join(".local/share/mise/shims/codex");
        let asdf_kilo = home.path().join(".asdf/shims/kilo");
        for bin in [&grok_bin, &claude_bin, &agy_bin, &mise_codex, &asdf_kilo] {
            write_executable(bin);
        }

        let dirs = host_executable_search_directories_for(&HostSearchEnv {
            home: Some(home.path()),
            ..Default::default()
        });

        assert_eq!(
            find_executable_in_directories("grok", &dirs),
            Some(grok_bin)
        );
        assert_eq!(
            find_executable_in_directories("claude", &dirs),
            Some(claude_bin)
        );
        assert_eq!(find_executable_in_directories("agy", &dirs), Some(agy_bin));
        assert_eq!(
            find_executable_in_directories("codex", &dirs),
            Some(mise_codex)
        );
        assert_eq!(
            find_executable_in_directories("kilo", &dirs),
            Some(asdf_kilo)
        );
    }

    #[test]
    fn search_directories_include_explicit_install_env_overrides() {
        let root = tempfile::tempdir().unwrap();
        let opencode_dir = root.path().join("custom-opencode");
        let muse_dir = root.path().join("custom-muse");
        let xdg_dir = root.path().join("xdg-bin");
        let pnpm_dir = root.path().join("pnpm-home");
        let path_dir = root.path().join("from-path");
        let path_var = std::env::join_paths([&path_dir]).unwrap();
        let dirs = host_executable_search_directories_for(&HostSearchEnv {
            path_var: Some(path_var.as_os_str()),
            home: Some(root.path()),
            opencode_install_dir: Some(&opencode_dir),
            muse_install_dir: Some(&muse_dir),
            xdg_bin_dir: Some(&xdg_dir),
            pnpm_home: Some(&pnpm_dir),
            ..Default::default()
        });

        let path_index = dirs.iter().position(|d| d == &path_dir).unwrap();
        let opencode_override_index = dirs.iter().position(|d| d == &opencode_dir).unwrap();
        let muse_override_index = dirs.iter().position(|d| d == &muse_dir).unwrap();
        let xdg_index = dirs.iter().position(|d| d == &xdg_dir).unwrap();
        let pnpm_index = dirs.iter().position(|d| d == &pnpm_dir).unwrap();
        let default_opencode_index = dirs
            .iter()
            .position(|d| d == &root.path().join(".opencode/bin"))
            .unwrap();
        assert!(path_index < opencode_override_index);
        assert!(opencode_override_index < muse_override_index);
        assert!(muse_override_index < xdg_index);
        assert!(xdg_index < pnpm_index);
        assert!(pnpm_index < default_opencode_index);
    }

    #[cfg(unix)]
    #[test]
    fn ignores_non_executable_files_on_unix() {
        let dir = tempfile::tempdir().unwrap();
        let non_exec = dir.path().join("opencode");
        std::fs::write(&non_exec, "#!/bin/sh\n").unwrap();
        let dirs = vec![dir.path().to_path_buf()];
        assert_eq!(find_executable_in_directories("opencode", &dirs), None);
    }
}
