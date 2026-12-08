use anyhow::{Context, Result, ensure};
use chrono_tz::Tz;
use reqwest::Url;
use serde::Deserialize;
use std::{net::SocketAddr, path::PathBuf, time::Duration};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub couchdb: Couch,
    pub mysql: Mysql,
    pub ntfy: Ntfy,
    pub vault_dir: Option<PathBuf>,
    #[serde(default = "timezone")]
    pub timezone: Tz,
    #[serde(default = "sync_interval")]
    pub sync_interval_secs: u64,
    #[serde(default = "poll_interval")]
    pub poll_interval_secs: u64,
    #[serde(default = "grace")]
    pub catch_up_secs: i64,
    #[serde(default = "http_bind")]
    pub http_bind: SocketAddr,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Couch {
    pub url: String,
    pub database: String,
    pub username: Option<String>,
    pub password: Option<String>,
    pub e2ee_passphrase: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Mysql {
    pub url: String,
    pub database: String,
    pub username: String,
    pub password: String,
}

impl Mysql {
    pub fn connection_options(&self) -> Result<sqlx::mysql::MySqlConnectOptions> {
        let url = Url::parse(&self.url).context("无效的 mysql.url")?;
        ensure!(
            url.scheme() == "mysql"
                && url.host_str().is_some()
                && url.username().is_empty()
                && url.password().is_none()
                && matches!(url.path(), "" | "/")
                && url.fragment().is_none(),
            "mysql.url 必须是 mysql://主机[:端口]，不能包含数据库名、用户名或密码"
        );
        ensure!(!self.username.trim().is_empty(), "mysql.username 不能为空");
        let options: sqlx::mysql::MySqlConnectOptions =
            self.url.parse().context("解析 mysql.url 连接选项失败")?;
        Ok(options.username(&self.username).password(&self.password))
    }

    pub fn database_identifier(&self) -> Result<String> {
        let name = &self.database;
        ensure!(
            (1..=64).contains(&name.len())
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')),
            "mysql.database 必须为 1–64 个英文字母、数字、下划线或连字符"
        );
        // Identifiers cannot be query parameters; validate before quoting.
        Ok(format!("`{name}`"))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ntfy {
    pub url: String,
    pub topic: String,
    pub token: Option<String>,
}

fn timezone() -> Tz {
    chrono_tz::Asia::Shanghai
}
fn sync_interval() -> u64 {
    30
}
fn poll_interval() -> u64 {
    5
}
fn grace() -> i64 {
    600
}
fn http_bind() -> SocketAddr {
    ([127, 0, 0, 1], 32575).into()
}

pub fn endpoint(base: &str, segments: &[&str]) -> Result<Url> {
    let mut url = Url::parse(base).context("无效的 HTTP 基础地址")?;
    ensure!(
        matches!(url.scheme(), "http" | "https")
            && url.host_str().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        "基础地址必须为 HTTP(S)，不能内嵌凭据、查询或片段"
    );
    let mut path = url
        .path_segments_mut()
        .map_err(|_| anyhow::anyhow!("基础地址不支持路径"))?;
    path.pop_if_empty();
    for segment in segments {
        path.push(segment);
    }
    drop(path);
    Ok(url)
}

impl Config {
    pub fn load(path: &str) -> Result<Self> {
        let content = std::fs::read_to_string(path).context("读取 YAML 配置失败")?;
        let c: Self = serde_yaml_ng::from_str(&content).context("解析 YAML 配置失败")?;
        ensure!(
            c.vault_dir.as_ref().is_none_or(|dir| dir.is_absolute()),
            "vault_dir 必须为专用的绝对路径"
        );
        ensure!(
            c.couchdb.username.is_some() == c.couchdb.password.is_some(),
            "CouchDB 用户名和密码必须同时配置"
        );
        ensure!(
            c.couchdb
                .e2ee_passphrase
                .as_deref()
                .is_none_or(|p| !p.is_empty()),
            "couchdb.e2ee_passphrase 不能为空字符串；未开启 E2EE 时请省略"
        );
        ensure!(
            !c.couchdb.database.is_empty() && !matches!(c.couchdb.database.as_str(), "." | ".."),
            "无效的 CouchDB 数据库名"
        );
        ensure!(
            !c.ntfy.topic.is_empty()
                && c.ntfy.topic.len() <= 64
                && c.ntfy
                    .topic
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')),
            "无效的 ntfy 频道名"
        );
        ensure!(
            (1..=86400).contains(&c.sync_interval_secs) && (1..=60).contains(&c.poll_interval_secs),
            "轮询间隔超出范围"
        );
        ensure!(
            (c.poll_interval_secs as i64..=604800).contains(&c.catch_up_secs),
            "补发窗口须至少等于提醒检查间隔且不超过 7 天"
        );
        c.mysql.database_identifier()?;
        c.mysql.connection_options()?;
        endpoint(&c.couchdb.url, &[&c.couchdb.database])?;
        endpoint(&c.ntfy.url, &[&c.ntfy.topic])?;
        Ok(c)
    }
}

pub fn http_client() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .redirect(reqwest::redirect::Policy::none())
        .build()?)
}

pub async fn success(request: reqwest::RequestBuilder) -> Result<reqwest::Response> {
    let response = request.send().await.map_err(reqwest::Error::without_url)?;
    ensure!(response.status().is_success(), "HTTP {}", response.status());
    Ok(response)
}

pub async fn json<T: serde::de::DeserializeOwned>(request: reqwest::RequestBuilder) -> Result<T> {
    Ok(success(request)
        .await?
        .json()
        .await
        .map_err(reqwest::Error::without_url)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mysql_config_connects_without_selecting_a_database() {
        let mysql: Mysql = serde_yaml_ng::from_str(
            r#"
url: 'mysql://db.example.com:3307?ssl-mode=required'
database: 'obsidian-notifier'
username: 'note@worker'
password: 'a#b@c:%!'
"#,
        )
        .unwrap();
        let opts = mysql.connection_options().unwrap();
        assert_eq!(opts.get_host(), "db.example.com");
        assert_eq!(opts.get_port(), 3307);
        assert_eq!(opts.get_database(), None);
        assert_eq!(opts.get_username(), "note@worker");
        assert_eq!(mysql.password, "a#b@c:%!");
        assert_eq!(mysql.database_identifier().unwrap(), "`obsidian-notifier`");
    }

    #[test]
    fn mysql_config_rejects_unsafe_database_names_and_embedded_dsn() {
        let mut mysql = Mysql {
            url: "mysql://user:secret@localhost/vault".into(),
            database: "vault".into(),
            username: "user".into(),
            password: String::new(),
        };
        for url in [
            "mysql://user:secret@localhost",
            "mysql://localhost/vault",
            "https://localhost",
        ] {
            mysql.url = url.into();
            assert!(mysql.connection_options().is_err());
        }
        for name in [
            "",
            "vault`; DROP DATABASE vault; --",
            "vault/name",
            &"a".repeat(65),
        ] {
            mysql.database = name.into();
            assert!(mysql.database_identifier().is_err());
        }
    }
}
