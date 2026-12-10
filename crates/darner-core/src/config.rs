//! Where the user's files live.
//!
//! Resolution order for each value: environment variable, then the config
//! file (`DARNER_CONFIG`, else `./darner.toml`), then the default.
//! See `darner.example.toml` at the repository root.

use std::ffi::OsStr;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::Deserialize;

use crate::policy::{ensure_outside_repo, is_within};

#[derive(Debug, Default, Clone)]
pub struct Config {
    /// The user's dump of the title.
    pub game_dir: Option<PathBuf>,
    /// Optional directory for temporary sparse physical-page pools under Wine.
    pub physical_pages_dir: Option<PathBuf>,
    /// Root for all derived data. Always outside the repository.
    pub cache_dir: PathBuf,
    /// What titles write and must keep (persistent local storage). Never
    /// inside the cache, which may be deleted at any time.
    pub data_dir: PathBuf,
    /// Other titles used to exercise platform-level code.
    pub test_titles: Vec<PathBuf>,
    /// The config file that was read, if any.
    pub source: Option<PathBuf>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct FileConfig {
    #[serde(default)]
    paths: FilePaths,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct FilePaths {
    game_dir: Option<PathBuf>,
    physical_pages_dir: Option<PathBuf>,
    cache_dir: Option<PathBuf>,
    data_dir: Option<PathBuf>,
    #[serde(default)]
    test_titles: Vec<PathBuf>,
}

impl Config {
    /// Loads configuration from the environment and the config file.
    pub fn load() -> Result<Self> {
        Self::load_from(Path::new("darner.toml"), |k| std::env::var_os(k))
    }

    fn load_from(
        default_path: &Path,
        env: impl Fn(&str) -> Option<std::ffi::OsString>,
    ) -> Result<Self> {
        let explicit = explicit_config_path(&env);
        let path = explicit.as_deref().unwrap_or(default_path);
        let (source, parsed) = match std::fs::symlink_metadata(path) {
            Err(err) if err.kind() == ErrorKind::NotFound => {
                anyhow::ensure!(
                    explicit.is_none(),
                    "DARNER_CONFIG points at {}, which does not exist",
                    path.display()
                );
                (None, FileConfig::default())
            }
            result => {
                let metadata = result.with_context(|| format!("checking {}", path.display()))?;
                // Follow links, but don't treat a dangling link as a missing optional file.
                let metadata = if metadata.is_symlink() {
                    std::fs::metadata(path)
                        .with_context(|| format!("resolving {}", path.display()))?
                } else {
                    metadata
                };
                anyhow::ensure!(
                    metadata.is_file(),
                    "{} is not a regular file",
                    path.display()
                );
                let text = std::fs::read_to_string(path)
                    .with_context(|| format!("reading {}", path.display()))?;
                let parsed: FileConfig =
                    toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
                (Some(path.to_path_buf()), parsed)
            }
        };
        Self::resolve(parsed.paths, source, env)
    }

    fn resolve(
        file: FilePaths,
        source: Option<PathBuf>,
        env: impl Fn(&str) -> Option<std::ffi::OsString>,
    ) -> Result<Self> {
        let env_path = |k: &str| env(k).filter(|v| !v.is_empty()).map(PathBuf::from);
        // An empty path in the file means unset, as it does in the environment:
        // the empty path is not "the default" but the process's working
        // directory, so `cache_dir = ''` wrote the cache into whatever folder
        // darner was started from instead of under `%LOCALAPPDATA%\darner`.
        let file_path = |p: Option<PathBuf>| p.filter(|p| !p.as_os_str().is_empty());
        let test_titles = match env("DARNER_TEST_TITLES") {
            Some(v) if !v.is_empty() => std::env::split_paths(&v)
                .filter(|p| !p.as_os_str().is_empty())
                .collect(),
            _ => file.test_titles.into_iter().filter(|p| !p.as_os_str().is_empty()).collect(),
        };
        let cache_dir = env_path("DARNER_CACHE_DIR")
            .or_else(|| file_path(file.cache_dir))
            .map_or_else(|| default_dir("cache", &env), Ok)?;
        let data_dir = env_path("DARNER_DATA_DIR")
            .or_else(|| file_path(file.data_dir))
            .map_or_else(|| default_dir("data", &env), Ok)?;
        let directory = file_path(file.physical_pages_dir);
        let physical_pages_dir = match env("DARNER_FILE_BACKED_PAGES").filter(|v| !v.is_empty()) {
            Some(v) if v == "1" => Some(directory.unwrap_or_else(|| cache_dir.join("physical-pages"))),
            Some(_) => None,
            None => directory,
        };
        if is_within(&data_dir, &cache_dir)? {
            anyhow::bail!(
                "data_dir ({}) must not be the cache_dir ({}) or inside it: the cache may be \
                 deleted at any time",
                data_dir.display(),
                cache_dir.display()
            );
        }
        Ok(Self {
            game_dir: env_path("DARNER_GAME_DIR").or_else(|| file_path(file.game_dir)),
            physical_pages_dir,
            cache_dir,
            data_dir,
            test_titles,
            source,
        })
    }

    /// Returns `<cache>/<sub>`, creating it, after checking the asset policy.
    pub fn cache_subdir(&self, sub: &str) -> Result<PathBuf> {
        subdir(&self.cache_dir, sub)
    }

    /// Creates the configured sparse-page pool directory only when a title
    /// will use it, and returns an absolute path that remains valid if the
    /// title changes the process working directory.
    pub fn prepare_page_files(&self) -> Result<Option<PathBuf>> {
        self.physical_pages_dir
            .as_ref()
            .map(|dir| checked_dir(std::path::absolute(dir)?))
            .transpose()
    }

    /// Returns `<data>/<sub>`, creating it, after checking the asset policy.
    pub fn data_subdir(&self, sub: &str) -> Result<PathBuf> {
        subdir(&self.data_dir, sub)
    }

    /// Every path this configuration resolves, for policy validation (`darner config`).
    pub fn configured_paths(&self) -> impl Iterator<Item = &Path> {
        self.game_dir
            .iter()
            .chain(&self.physical_pages_dir)
            .chain(&self.test_titles)
            .map(PathBuf::as_path)
            .chain([self.cache_dir.as_path(), self.data_dir.as_path()])
    }
}

/// The config file explicitly named by the environment, if any. An empty
/// `DARNER_CONFIG` means unset, like the other path variables.
fn explicit_config_path(env: impl Fn(&str) -> Option<std::ffi::OsString>) -> Option<PathBuf> {
    env("DARNER_CONFIG")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn subdir(root: &Path, sub: &str) -> Result<PathBuf> {
    checked_dir(root.join(sub))
}

fn checked_dir(dir: PathBuf) -> Result<PathBuf> {
    ensure_outside_repo(&dir)?;
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    Ok(dir)
}

/// What asked for a pipelines folder other than `<cache>/pipelines`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PipelinesFrom {
    /// `DARNER_PIPELINE_CACHE_DIR`.
    Env,
    /// `pipeline_cache_dir` in the title's settings file.
    Settings,
}

/// The pipelines folder asked for and what asked: the environment's
/// (`DARNER_PIPELINE_CACHE_DIR`) before the settings file's
/// (`pipeline_cache_dir`). An empty value, or `default` in the file, asks
/// for none: `<cache>/pipelines` is then the folder.
pub fn pipelines_override(env: Option<&OsStr>, setting: Option<&str>) -> Option<(PathBuf, PipelinesFrom)> {
    // Surrounding spaces and quotes go, as cmd keeps them (`set X="D:\a b"`);
    // a value that is no Unicode is taken as it is.
    let env = env.map(|v| v.to_str().map_or(v, |s| OsStr::new(unquoted(s))));
    if let Some(dir) = env.filter(|v| !v.is_empty()) {
        return Some((PathBuf::from(dir), PipelinesFrom::Env));
    }
    let dir = setting
        .map(unquoted)
        .filter(|v| !v.is_empty() && !v.eq_ignore_ascii_case("default"))?;
    Some((PathBuf::from(dir), PipelinesFrom::Settings))
}

fn unquoted(value: &str) -> &str {
    value.trim().trim_matches('"').trim()
}

/// Returns `dir` as an absolute path, creating it, after checking that it is
/// outside the source tree: a cache folder kept elsewhere than under the
/// cache's root.
pub fn cache_dir_at(dir: &Path) -> Result<PathBuf> {
    let dir = std::path::absolute(dir).with_context(|| format!("resolving {}", dir.display()))?;
    checked_dir(dir)
}

/// The folder for everything of ours (settings, logs, caches, saves,
/// downloads) when `DARNER_HOME` names one: for a full C: drive, e.g.
/// `setx DARNER_HOME D:\darner`. Else `%LOCALAPPDATA%\darner`.
#[must_use]
pub fn home_override() -> Option<PathBuf> {
    home_override_from(|k| std::env::var_os(k))
}

fn home_override_from(env: impl Fn(&str) -> Option<std::ffi::OsString>) -> Option<PathBuf> {
    env("DARNER_HOME").filter(|v| !v.is_empty()).map(PathBuf::from)
}

/// Whether `dir` can be made (or is there) and written in.
fn writable(dir: &std::path::Path) -> bool {
    if std::fs::create_dir_all(dir).is_err() {
        return false;
    }
    let probe = dir.join(format!(".darner-write-{}", std::process::id()));
    let ok = std::fs::write(&probe, b"").is_ok();
    let _ = std::fs::remove_file(&probe);
    ok
}

/// With no `DARNER_HOME`: when `%LOCALAPPDATA%\darner` cannot be made or written in
/// (os error 5 on a PC where Explorer makes it: a process at low integrity, started from a
/// sandbox or some download managers, or a deny entry on the folder), `DARNER_HOME` is set
/// to `%USERPROFILE%\AppData\LocalLow\darner`, which such a process can write. Returns
/// the folder taken, to say. Call before any other thread starts (it sets the environment).
///
/// # Safety
/// No other thread may read or write the environment meanwhile.
#[must_use]
pub unsafe fn home_fallback() -> Option<PathBuf> {
    if home_override().is_some() {
        return None;
    }
    let local = PathBuf::from(std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty())?).join("darner");
    if writable(&local) {
        return None;
    }
    let low = PathBuf::from(std::env::var_os("USERPROFILE").filter(|v| !v.is_empty())?)
        .join("AppData")
        .join("LocalLow")
        .join("darner");
    if !writable(&low) {
        return None;
    }
    // SAFETY: the caller's.
    unsafe { std::env::set_var("DARNER_HOME", &low) };
    Some(low)
}

/// `%LOCALAPPDATA%/darner/<name>` (elsewhere the XDG or home cache), or
/// `DARNER_HOME/<name>`.
fn default_dir(
    name: &str,
    env: impl Fn(&str) -> Option<std::ffi::OsString>,
) -> Result<PathBuf> {
    if let Some(home) = home_override_from(&env) {
        return Ok(home.join(name));
    }
    let non_empty = |k| env(k).filter(|v| !v.is_empty());
    let base = non_empty("LOCALAPPDATA")
        .or_else(|| non_empty("XDG_CACHE_HOME"))
        .map(PathBuf::from)
        .or_else(|| non_empty("HOME").map(|h| PathBuf::from(h).join(".cache")))
        .context("cannot determine a user directory; set DARNER_CACHE_DIR and DARNER_DATA_DIR")?;
    Ok(base.join("darner").join(name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    fn isolated_paths(dir: &Path) -> impl Fn(&str) -> Option<OsString> {
        move |key| match key {
            "DARNER_CACHE_DIR" => Some(dir.join("cache").into_os_string()),
            "DARNER_DATA_DIR" => Some(dir.join("data").into_os_string()),
            _ => None,
        }
    }

    #[test]
    fn default_config_path_cannot_be_a_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("darner.toml");
        std::fs::create_dir(&path).unwrap();

        let error = Config::load_from(&path, |_| None).unwrap_err().to_string();
        assert!(error.contains("darner.toml"), "{error}");
        assert!(error.contains("not a regular file"), "{error}");
    }

    #[test]
    fn explicit_config_path_cannot_be_a_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("custom.toml");
        std::fs::create_dir(&path).unwrap();
        let env = |k: &str| (k == "DARNER_CONFIG").then(|| path.clone().into_os_string());

        let error = Config::load_from(&tmp.path().join("darner.toml"), env)
            .unwrap_err()
            .to_string();
        assert!(error.contains("custom.toml"), "{error}");
        assert!(error.contains("not a regular file"), "{error}");
    }

    #[test]
    fn missing_default_config_is_optional() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("darner.toml");
        let cfg = Config::load_from(&path, isolated_paths(tmp.path())).unwrap();
        assert!(cfg.source.is_none());
    }

    #[test]
    fn missing_explicit_config_does_not_fall_back_to_default() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("custom.toml");
        let default = tmp.path().join("darner.toml");
        std::fs::write(&default, "[paths]\n").unwrap();
        let env = |k: &str| (k == "DARNER_CONFIG").then(|| path.clone().into_os_string());

        let error = Config::load_from(&default, env).unwrap_err().to_string();
        assert!(
            error.contains("DARNER_CONFIG") && error.contains("custom.toml"),
            "{error}"
        );
        assert!(error.contains("does not exist"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn default_config_can_link_to_a_regular_file() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("darner.toml");
        std::fs::write(
            tmp.path().join("shared.toml"),
            "[paths]\ngame_dir = 'my-game'\n",
        )
        .unwrap();
        std::os::unix::fs::symlink("shared.toml", &path).unwrap();

        let cfg = Config::load_from(&path, isolated_paths(tmp.path())).unwrap();
        assert_eq!(cfg.source, Some(path));
        assert_eq!(cfg.game_dir, Some(PathBuf::from("my-game")));
    }

    #[cfg(unix)]
    #[test]
    fn dangling_default_config_link_is_not_treated_as_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("darner.toml");
        std::os::unix::fs::symlink("missing.toml", &path).unwrap();

        let error = Config::load_from(&path, |_| None).unwrap_err().to_string();
        assert!(
            error.contains("resolving") && error.contains("darner.toml"),
            "{error}"
        );
    }

    #[test]
    fn an_empty_path_in_the_file_means_unset() {
        // The defaults are the user's directories. Answer for them through the
        // injected environment, so that this test holds whether `default_dir`
        // reads the process's environment (as it does today) or the injected
        // one (as #315 makes it): with the latter, an env that answers nothing
        // cannot resolve a user directory at all, and this test would fail for
        // a reason that has nothing to do with the empty path it is about.
        let user_dirs = |k: &str| match k {
            "LOCALAPPDATA" => Some(std::ffi::OsString::from("appdata")),
            "XDG_CACHE_HOME" => Some(std::ffi::OsString::from("xdg-cache")),
            "HOME" => Some(std::ffi::OsString::from("home")),
            _ => None,
        };
        let resolve = |text: &str| {
            let file: FileConfig = toml::from_str(text).unwrap();
            Config::resolve(file.paths, None, user_dirs).unwrap()
        };
        let default = resolve("");
        // `cache_dir = ''` used to be the empty path, and `Path::new("").join`
        // put every cache file in the process's working directory.
        let empty = resolve(
            "[paths]\ncache_dir = ''\ndata_dir = ''\ngame_dir = ''\n\
             physical_pages_dir = ''\ntest_titles = ['']",
        );
        assert_eq!(empty.cache_dir, default.cache_dir);
        assert_eq!(empty.data_dir, default.data_dir);
        assert_eq!(empty.game_dir, None);
        assert_eq!(empty.physical_pages_dir, None);
        assert!(empty.test_titles.is_empty());
        // A path that is not empty still wins over the default.
        let set = resolve("[paths]\ncache_dir = 'my-cache'\ndata_dir = 'my-data'");
        assert_eq!(set.cache_dir, Path::new("my-cache"));
        assert_eq!(set.data_dir, Path::new("my-data"));
    }

    #[test]
    fn page_files_are_opt_in_and_respect_the_override() {
        let resolve = |text: &str, switch: Option<&str>| {
            let file: FileConfig = toml::from_str(text).unwrap();
            Config::resolve(file.paths, None, |key| match key {
                "DARNER_FILE_BACKED_PAGES" => switch.map(OsString::from),
                "DARNER_HOME" => Some(OsString::from("home")),
                _ => None,
            })
            .unwrap()
            .physical_pages_dir
        };
        let cache = "[paths]\ncache_dir = 'cache'";
        let disk = "[paths]\nphysical_pages_dir = 'pool'";
        assert_eq!(resolve(cache, None), None);
        assert_eq!(resolve("[paths]\nphysical_pages_dir = ''", None), None);
        assert_eq!(
            resolve(cache, Some("1")),
            Some(Path::new("cache").join("physical-pages"))
        );
        assert_eq!(resolve(disk, None), Some("pool".into()));
        assert_eq!(resolve(disk, Some("0")), None);
        assert_eq!(resolve(disk, Some("1")), Some("pool".into()));
    }

    #[test]
    fn page_file_directory_inside_repo_is_refused() {
        let cfg = Config {
            physical_pages_dir: Some(Path::new(env!("CARGO_MANIFEST_DIR")).join("pages")),
            ..Default::default()
        };
        assert!(cfg.prepare_page_files().is_err());
    }

    #[test]
    fn invalid_page_file_directory_fails_instead_of_falling_back() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("not-a-directory");
        std::fs::write(&file, []).unwrap();
        let cfg = Config {
            physical_pages_dir: Some(file),
            ..Default::default()
        };
        assert!(cfg.prepare_page_files().is_err());
    }

    #[test]
    fn environment_overrides_file() {
        let file = FilePaths {
            game_dir: Some("from-file".into()),
            cache_dir: Some("cache-from-file".into()),
            ..Default::default()
        };
        let env = |k: &str| match k {
            "DARNER_GAME_DIR" => Some(OsString::from("from-env")),
            "DARNER_HOME" => Some(OsString::from("home")),
            _ => None,
        };
        let cfg = Config::resolve(file, None, env).unwrap();
        assert_eq!(cfg.game_dir.unwrap(), PathBuf::from("from-env"));
        assert_eq!(cfg.cache_dir, PathBuf::from("cache-from-file"));
    }

    #[test]
    fn empty_env_values_are_ignored() {
        let file = FilePaths {
            game_dir: Some("from-file".into()),
            ..Default::default()
        };
        let env = |k: &str| match k {
            "DARNER_GAME_DIR" => Some(OsString::new()),
            "DARNER_HOME" => Some(OsString::from("home")),
            _ => None,
        };
        let cfg = Config::resolve(file, None, env).unwrap();
        assert_eq!(cfg.game_dir.unwrap(), PathBuf::from("from-file"));
    }

    #[test]
    fn empty_test_titles_env_is_ignored() {
        let file = FilePaths {
            test_titles: vec!["from-file".into()],
            ..Default::default()
        };
        let env = |k: &str| match k {
            "DARNER_TEST_TITLES" => Some(OsString::new()),
            "DARNER_HOME" => Some(OsString::from("home")),
            _ => None,
        };
        let cfg = Config::resolve(file, None, env).unwrap();
        assert_eq!(cfg.test_titles, vec![PathBuf::from("from-file")]);
    }

    #[test]
    fn test_titles_env_splits_paths() {
        let value = std::env::join_paths(["first", "second"]).unwrap();
        let file = FilePaths::default();
        let env = |k: &str| match k {
            "DARNER_TEST_TITLES" => Some(value.clone()),
            "DARNER_HOME" => Some(OsString::from("home")),
            _ => None,
        };
        let cfg = Config::resolve(file, None, env).unwrap();
        assert_eq!(
            cfg.test_titles,
            vec![PathBuf::from("first"), PathBuf::from("second")]
        );
    }

    #[test]
    fn darner_home_sets_default_cache_and_data_below_file_and_dir_overrides() {
        let base_only = Config::resolve(FilePaths::default(), None, |k| match k {
            "LOCALAPPDATA" => Some(OsString::from("appdata")),
            _ => None,
        })
        .unwrap();
        assert_eq!(base_only.cache_dir, Path::new("appdata/darner/cache"));
        assert_eq!(base_only.data_dir, Path::new("appdata/darner/data"));

        let with_home = Config::resolve(FilePaths::default(), None, |k| match k {
            "DARNER_HOME" => Some(OsString::from("d-home")),
            "LOCALAPPDATA" => Some(OsString::from("appdata")),
            _ => None,
        })
        .unwrap();
        assert_eq!(with_home.cache_dir, Path::new("d-home/cache"));
        assert_eq!(with_home.data_dir, Path::new("d-home/data"));

        let file_wins = Config::resolve(
            FilePaths {
                cache_dir: Some("toml-cache".into()),
                data_dir: Some("toml-data".into()),
                ..Default::default()
            },
            None,
            |k| (k == "DARNER_HOME").then(|| OsString::from("d-home")),
        )
        .unwrap();
        assert_eq!(file_wins.cache_dir, Path::new("toml-cache"));
        assert_eq!(file_wins.data_dir, Path::new("toml-data"));

        let env_wins = Config::resolve(
            FilePaths {
                cache_dir: Some("toml-cache".into()),
                data_dir: Some("toml-data".into()),
                ..Default::default()
            },
            None,
            |k| match k {
                "DARNER_HOME" => Some(OsString::from("d-home")),
                "DARNER_CACHE_DIR" => Some(OsString::from("env-cache")),
                "DARNER_DATA_DIR" => Some(OsString::from("env-data")),
                _ => None,
            },
        )
        .unwrap();
        assert_eq!(env_wins.cache_dir, Path::new("env-cache"));
        assert_eq!(env_wins.data_dir, Path::new("env-data"));
    }

    #[test]
    fn empty_home_and_system_base_vars_fall_through() {
        let cfg = Config::resolve(FilePaths::default(), None, |k| match k {
            "DARNER_HOME" | "LOCALAPPDATA" | "XDG_CACHE_HOME" => Some(OsString::new()),
            "HOME" => Some(OsString::from("/tmp/user")),
            _ => None,
        })
        .unwrap();
        assert_eq!(cfg.cache_dir, Path::new("/tmp/user/.cache/darner/cache"));
        assert_eq!(cfg.data_dir, Path::new("/tmp/user/.cache/darner/data"));

        let err = Config::resolve(FilePaths::default(), None, |_| Some(OsString::new()))
            .unwrap_err()
            .to_string();
        assert!(err.contains("DARNER_CACHE_DIR"), "{err}");
    }

    #[test]
    fn configured_paths_include_page_files_when_set() {
        let cfg = Config {
            game_dir: Some("game".into()),
            physical_pages_dir: Some("pages".into()),
            cache_dir: "cache".into(),
            data_dir: "data".into(),
            test_titles: vec!["t1".into()],
            source: None,
        };
        let all: Vec<&Path> = cfg.configured_paths().collect();
        assert_eq!(
            all,
            vec![
                Path::new("game"),
                Path::new("pages"),
                Path::new("t1"),
                Path::new("cache"),
                Path::new("data"),
            ]
        );
    }

    #[test]
    fn empty_config_env_is_ignored() {
        let empty = |k: &str| (k == "DARNER_CONFIG").then(OsString::new);
        assert_eq!(explicit_config_path(empty), None);
        let set = |k: &str| (k == "DARNER_CONFIG").then(|| OsString::from("custom.toml"));
        assert_eq!(
            explicit_config_path(set),
            Some(PathBuf::from("custom.toml"))
        );
    }

    #[test]
    fn example_config_parses() {
        let text = include_str!("../../../darner.example.toml");
        let parsed: FileConfig = toml::from_str(text).unwrap();
        assert!(parsed.paths.game_dir.is_some());
    }

    #[test]
    fn cache_inside_repo_is_refused() {
        let inside = Path::new(env!("CARGO_MANIFEST_DIR")).join("cache");
        let cfg = Config {
            cache_dir: inside,
            ..Default::default()
        };
        assert!(cfg.cache_subdir("x").is_err());
    }

    #[test]
    fn data_inside_repo_is_refused() {
        let inside = Path::new(env!("CARGO_MANIFEST_DIR")).join("data");
        let cfg = Config {
            data_dir: inside,
            ..Default::default()
        };
        assert!(cfg.data_subdir("x").is_err());
    }

    fn resolve_dirs(cache: &Path, data: &Path) -> Result<Config> {
        let file = FilePaths {
            cache_dir: Some(cache.to_path_buf()),
            data_dir: Some(data.to_path_buf()),
            ..Default::default()
        };
        Config::resolve(file, None, |_| None)
    }

    #[test]
    fn data_dir_equal_to_cache_dir_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(resolve_dirs(tmp.path(), tmp.path()).is_err());
    }

    #[test]
    fn data_dir_inside_cache_dir_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join("cache");
        assert!(resolve_dirs(&cache, &cache.join("data")).is_err());
        assert!(resolve_dirs(&cache, &cache.join("a/../data")).is_err());
    }

    #[test]
    fn sibling_with_similar_prefix_and_cache_inside_data_are_allowed() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join("cache");
        assert!(resolve_dirs(&cache, &tmp.path().join("cache-old")).is_ok());
        let data = tmp.path().join("data");
        assert!(resolve_dirs(&data.join("cache"), &data).is_ok());
    }

    // The port source's pipelines-folder override and `cache_dir_at`.

    fn os(v: &str) -> Option<&OsStr> {
        Some(OsStr::new(v))
    }

    #[test]
    fn neither_asks_for_no_pipelines_folder() {
        assert_eq!(pipelines_override(None, None), None);
    }

    #[test]
    fn the_environment_names_the_pipelines_folder() {
        assert_eq!(
            pipelines_override(os(r"D:\pso"), None),
            Some((PathBuf::from(r"D:\pso"), PipelinesFrom::Env))
        );
    }

    #[test]
    fn the_settings_file_names_the_pipelines_folder() {
        assert_eq!(
            pipelines_override(None, Some(r"E:\darner\pipelines")),
            Some((PathBuf::from(r"E:\darner\pipelines"), PipelinesFrom::Settings))
        );
    }

    #[test]
    fn the_environment_wins_over_the_settings_file() {
        assert_eq!(
            pipelines_override(os(r"D:\pso"), Some(r"E:\darner\pipelines")),
            Some((PathBuf::from(r"D:\pso"), PipelinesFrom::Env))
        );
    }

    #[test]
    fn an_empty_environment_value_is_as_unset() {
        assert_eq!(pipelines_override(os(""), None), None);
        assert_eq!(
            pipelines_override(os(""), Some(r"E:\darner\pipelines")),
            Some((PathBuf::from(r"E:\darner\pipelines"), PipelinesFrom::Settings))
        );
    }

    #[test]
    fn default_or_nothing_in_the_settings_file_is_as_unset() {
        for nothing in ["", "   ", "default", "Default", " default ", "\"\""] {
            assert_eq!(pipelines_override(None, Some(nothing)), None, "{nothing:?}");
        }
        assert_eq!(
            pipelines_override(os(r"D:\pso"), Some("default")),
            Some((PathBuf::from(r"D:\pso"), PipelinesFrom::Env))
        );
    }

    #[test]
    fn the_settings_file_value_is_trimmed_and_unquoted() {
        assert_eq!(
            pipelines_override(None, Some("  \"E:\\my cache\\pipelines\" ")),
            Some((PathBuf::from(r"E:\my cache\pipelines"), PipelinesFrom::Settings))
        );
    }

    /// cmd keeps the quotes of `set DARNER_PIPELINE_CACHE_DIR="D:\my pso"` and
    /// the space before `&&`; the variable is read as the file's value is.
    #[test]
    fn the_environment_value_is_trimmed_and_unquoted() {
        for value in ["\"D:\\my pso\"", "D:\\my pso ", " \"D:\\my pso\" "] {
            assert_eq!(
                pipelines_override(os(value), None),
                Some((PathBuf::from(r"D:\my pso"), PipelinesFrom::Env)),
                "{value:?}"
            );
        }
        // Quotes alone are as unset.
        assert_eq!(pipelines_override(os("\"\""), None), None);
    }

    /// A folder of this test's own under the system's temporary folder.
    fn ported_scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("darner-core-config-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn a_cache_folder_elsewhere_is_created_and_absolute() {
        let root = ported_scratch("made");
        let made = cache_dir_at(&root.join("a").join("pipelines")).expect("a folder under the temporary folder");
        assert!(made.is_absolute());
        assert!(made.is_dir());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_cache_folder_that_cannot_be_made_is_refused() {
        let root = ported_scratch("refused");
        std::fs::create_dir_all(&root).expect("the scratch folder");
        let file = root.join("a-file");
        std::fs::write(&file, b"").expect("the scratch file");
        assert!(cache_dir_at(&file.join("pipelines")).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_cache_folder_inside_the_source_tree_is_refused() {
        let inside = Path::new(env!("CARGO_MANIFEST_DIR")).join("pipelines-never-made");
        assert!(cache_dir_at(&inside).is_err());
        assert!(!inside.exists());
    }
}
