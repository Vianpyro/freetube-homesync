use std::path::{Path, PathBuf};

use serde::Deserialize;

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("invalid config: {0}")]
    Invalid(String),
    #[error("cannot read {path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("no user config or local data directory on this system")]
    NoConfigDir,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Os {
    Windows,
    MacOs,
    Linux,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub server_url: Option<String>,
    pub data_dir: Option<PathBuf>,
    pub process_names: Vec<String>,
    pub poll_secs: u64,
    /// Loopback port of the login callback: `http://127.0.0.1:<port>/callback` must be a
    /// registered redirect URI at the identity provider.
    pub callback_port: u16,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            server_url: None,
            data_dir: None,
            process_names: default_process_names(),
            poll_secs: 30,
            callback_port: 47821,
        }
    }
}

impl Config {
    pub fn parse(text: &str) -> Result<Self, ConfigError> {
        let mut config: Self =
            toml::from_str(text).map_err(|e| ConfigError::Invalid(e.to_string()))?;
        check_config(&config)?;
        if let Some(url) = &mut config.server_url {
            url.truncate(without_trailing_slash(url).len());
        }
        Ok(config)
    }

    /// A missing file is not an error: it yields the defaults.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        match std::fs::read_to_string(path) {
            Ok(text) => Self::parse(&text),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(source) => Err(ConfigError::Io {
                path: path.to_owned(),
                source,
            }),
        }
    }
}

fn invalid(msg: String) -> ConfigError {
    ConfigError::Invalid(msg)
}

fn check_config(config: &Config) -> Result<(), ConfigError> {
    if let Some(url) = &config.server_url {
        check_server_url(url)?;
    }
    if config.poll_secs == 0 {
        return Err(invalid("poll_secs must be >= 1".into()));
    }
    if config.callback_port < 1024 {
        return Err(invalid(
            "callback_port must be between 1024 and 65535".into(),
        ));
    }
    if config.process_names.is_empty() || config.process_names.iter().any(|n| n.trim().is_empty()) {
        return Err(invalid(
            "process_names must be a non-empty list of non-blank names".into(),
        ));
    }
    Ok(())
}

fn check_server_url(url: &str) -> Result<(), ConfigError> {
    let no_credentials = |u: &url::Url| u.username().is_empty() && u.password().is_none();
    match https_or_loopback(url) {
        Some(parsed) if no_credentials(&parsed) => Ok(()),
        _ => Err(invalid(format!(
            "server_url = \"{url}\" must be https://host (http:// is only allowed for 127.0.0.1 and localhost, and no credentials)"
        ))),
    }
}

/// `raw` as a URL if it is https with a host, or http on the loopback host (local tests).
pub fn https_or_loopback(raw: &str) -> Option<url::Url> {
    let url = url::Url::parse(raw).ok()?;
    let ok = match url.scheme() {
        "https" => url.host_str().is_some_and(|h| !h.is_empty()),
        "http" => matches!(url.host_str(), Some("127.0.0.1" | "localhost")),
        _ => false,
    };
    ok.then_some(url)
}

/// A server or issuer URL in the one form kept in the config, used as the keychain account
/// and compared: without trailing slashes.
pub fn without_trailing_slash(url: &str) -> &str {
    url.trim_end_matches('/')
}

pub fn default_process_names() -> Vec<String> {
    ["FreeTube.exe", "FreeTube", "freetube"]
        .map(String::from)
        .to_vec()
}

pub fn current_os() -> Os {
    if cfg!(target_os = "windows") {
        Os::Windows
    } else if cfg!(target_os = "macos") {
        Os::MacOs
    } else {
        Os::Linux
    }
}

/// Where FreeTube may keep its data, in order of preference.
pub fn freetube_data_dir_candidates(os: Os, home: &Path, appdata: Option<&Path>) -> Vec<PathBuf> {
    match os {
        Os::Windows => appdata.map(|a| a.join("FreeTube")).into_iter().collect(),
        Os::MacOs => vec![home.join("Library/Application Support/FreeTube")],
        Os::Linux => vec![
            home.join(".config/FreeTube"),
            home.join(".var/app/io.freetubeapp.FreeTube/config/FreeTube"),
        ],
    }
}

/// Where `config.toml` lives.
pub fn client_dir() -> Result<PathBuf, ConfigError> {
    client_dir_from(dirs::config_dir())
}

/// Where the state, its backups and the lock live: local data, not configuration (the
/// state runs to megabytes, and roaming profiles must not carry it).
pub fn state_dir() -> Result<PathBuf, ConfigError> {
    client_dir_from(dirs::data_local_dir())
}

fn client_dir_from(config_dir: Option<PathBuf>) -> Result<PathBuf, ConfigError> {
    config_dir
        .map(|d| d.join("freetube-homesync"))
        .ok_or(ConfigError::NoConfigDir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_when_empty() {
        let c = Config::parse("").unwrap();
        assert_eq!(c, Config::default());
        assert_eq!(c.poll_secs, 30);
        assert_eq!(c.process_names, ["FreeTube.exe", "FreeTube", "freetube"]);
        assert_eq!(c.server_url, None);
        assert_eq!(c.data_dir, None);
    }

    #[test]
    fn values_are_read() {
        let c = Config::parse("server_url = \"https://a.b\"\ndata_dir = \"/x\"\nprocess_names = [\"p\"]\npoll_secs = 5").unwrap();
        assert_eq!(c.server_url.as_deref(), Some("https://a.b"));
        assert_eq!(c.data_dir, Some(PathBuf::from("/x")));
        assert_eq!(c.process_names, ["p"]);
        assert_eq!(c.poll_secs, 5);
    }

    #[test]
    fn server_url_is_kept_without_trailing_slashes() {
        let c = Config::parse("server_url = \"https://a.b/x//\"").unwrap();
        assert_eq!(c.server_url.as_deref(), Some("https://a.b/x"));
        assert_eq!(without_trailing_slash("https://a.b"), "https://a.b");
        assert_eq!(
            https_or_loopback("http://localhost:1/x").map(String::from),
            Some("http://localhost:1/x".into())
        );
        assert_eq!(https_or_loopback("http://example.com"), None);
        assert_eq!(https_or_loopback("not a url"), None);
    }

    #[test]
    fn unknown_key_is_an_error() {
        assert!(Config::parse("pol_secs = 5").is_err());
    }

    #[test]
    fn malformed_toml_names_the_problem() {
        let e = Config::parse("poll_secs = \"x\"").unwrap_err().to_string();
        assert!(e.contains("poll_secs"), "{e}");
    }

    #[test]
    fn server_url_must_be_https_except_loopback() {
        for ok in [
            "https://sync.example.com",
            "http://127.0.0.1",
            "http://127.0.0.1:8080",
            "http://127.0.0.1/x",
            "http://localhost",
            "http://localhost:3000/api",
        ] {
            assert!(
                Config::parse(&format!("server_url = \"{ok}\"")).is_ok(),
                "{ok}"
            );
        }
        for bad in [
            "http://example.com",
            "ftp://x",
            "sync.example.com",
            "http://localhost.evil.com",
            "http://127.0.0.1.evil.com",
            "http://localhostx",
            "",
            "http://127.0.0.1:80@evil.com",
            "http://localhost:@evil.com",
            "https://",
            "https://user:pw@host",
        ] {
            let e = Config::parse(&format!("server_url = \"{bad}\""))
                .unwrap_err()
                .to_string();
            assert!(e.contains("server_url") && e.contains(bad), "{e}");
        }
    }

    #[test]
    fn candidates_per_os() {
        let home = Path::new("/h");
        let appdata = Path::new("/a");
        assert_eq!(
            freetube_data_dir_candidates(Os::Windows, home, Some(appdata)),
            [appdata.join("FreeTube")]
        );
        assert!(freetube_data_dir_candidates(Os::Windows, home, None).is_empty());
        assert_eq!(
            freetube_data_dir_candidates(Os::MacOs, home, None),
            [home.join("Library/Application Support/FreeTube")]
        );
        assert_eq!(
            freetube_data_dir_candidates(Os::Linux, home, None),
            [
                home.join(".config/FreeTube"),
                home.join(".var/app/io.freetubeapp.FreeTube/config/FreeTube")
            ]
        );
    }

    #[test]
    fn current_os_matches_target() {
        let expected = if cfg!(target_os = "windows") {
            Os::Windows
        } else if cfg!(target_os = "macos") {
            Os::MacOs
        } else {
            Os::Linux
        };
        assert_eq!(current_os(), expected);
    }

    #[test]
    fn missing_file_gives_defaults() {
        let p = std::env::temp_dir().join("ftsync-nonexistent-dir/config.toml");
        assert_eq!(Config::load(&p).unwrap(), Config::default());
    }

    #[test]
    fn load_reads_file_and_reports_io_errors() {
        let dir = std::env::temp_dir().join(format!("ftsync-cfg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("config.toml");
        std::fs::write(&f, "poll_secs = 7").unwrap();
        assert_eq!(Config::load(&f).unwrap().poll_secs, 7);
        // a directory is not readable as a file: error, not defaults
        assert!(matches!(Config::load(&dir), Err(ConfigError::Io { .. })));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn client_dir_appends_app_name_or_fails() {
        assert_eq!(
            client_dir_from(Some(PathBuf::from("/c"))).unwrap(),
            Path::new("/c/freetube-homesync")
        );
        assert!(matches!(
            client_dir_from(None),
            Err(ConfigError::NoConfigDir)
        ));
    }

    #[test]
    fn callback_port_defaults_and_must_be_unprivileged() {
        assert_eq!(Config::parse("").unwrap().callback_port, 47821);
        for ok in [1024, 8080, 65535] {
            let c = Config::parse(&format!("callback_port = {ok}")).unwrap();
            assert_eq!(c.callback_port, ok);
        }
        for bad in ["0", "80", "1023", "65536", "-1"] {
            let e = Config::parse(&format!("callback_port = {bad}"))
                .unwrap_err()
                .to_string();
            assert!(e.contains("callback_port"), "{bad}: {e}");
        }
    }

    #[test]
    fn poll_secs_must_be_positive() {
        let e = Config::parse("poll_secs = 0").unwrap_err().to_string();
        assert!(e.contains("poll_secs"), "{e}");
        assert!(Config::parse("poll_secs = 1").is_ok());
    }

    #[test]
    fn process_names_must_be_non_blank() {
        for bad in [
            "process_names = []",
            "process_names = [\"\"]",
            "process_names = [\"a\", \"  \"]",
        ] {
            let e = Config::parse(bad).unwrap_err().to_string();
            assert!(e.contains("process_names"), "{bad}: {e}");
        }
    }
}
