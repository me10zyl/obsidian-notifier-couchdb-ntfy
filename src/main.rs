mod config;
mod couch;
mod db;
mod e2ee;
mod http;
mod tasks;

use anyhow::{Context, Result, bail};
use config::{Config, endpoint, success};
use fs2::FileExt;
use std::{fs, sync::Arc, time::Duration};
use tokio::{
    signal,
    sync::watch,
    time::{MissedTickBehavior, interval},
};

#[derive(Clone)]
struct Snapshot {
    seq: serde_json::Value,
    tasks: Vec<tasks::Task>,
}

async fn refresh(
    client: &reqwest::Client,
    c: &Config,
    prior: Option<&Snapshot>,
) -> Result<Option<Snapshot>> {
    let before = couch::sequence(client, &c.couchdb).await?;
    if prior.is_some_and(|p| p.seq == before) {
        return Ok(None);
    }
    let notes = couch::snapshot(client, &c.couchdb, &before).await?;
    let root = c.vault_dir.clone();
    let tasks = tokio::task::spawn_blocking(move || -> Result<Vec<_>> {
        match root {
            Some(root) => {
                let stage = couch::materialize(&notes, &root)?;
                let mut tasks = Vec::new();
                for (path, _) in notes {
                    let text = fs::read_to_string(stage.path().join(&path))?;
                    tasks.extend(tasks::scan(&path, &text));
                }
                couch::publish(stage, &root)?;
                Ok(tasks)
            }
            None => Ok(notes
                .iter()
                .flat_map(|(path, text)| tasks::scan(path, text))
                .collect()),
        }
    })
    .await??;
    Ok(Some(Snapshot { seq: before, tasks }))
}

async fn sync_loop(
    client: reqwest::Client,
    c: Arc<Config>,
    tx: watch::Sender<Option<Arc<Snapshot>>>,
) {
    let mut tick = interval(Duration::from_secs(c.sync_interval_secs));
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut last: Option<Arc<Snapshot>> = None;
    let mut healthy = false;
    loop {
        tokio::select! {
            _ = tx.closed() => return,
            _ = tick.tick() => {}
        }
        match refresh(&client, &c, last.as_deref()).await {
            Ok(new) => {
                let changed = new.is_some();
                if let Some(new) = new {
                    last = Some(Arc::new(new));
                }
                if (changed || !healthy) && tx.send(last.clone()).is_err() {
                    return;
                }
                healthy = true;
            }
            Err(err) => {
                eprintln!("CouchDB 同步失败，暂停提醒: {err:#}");
                if healthy && tx.send(None).is_err() {
                    return;
                }
                healthy = false;
            }
        }
    }
}

async fn notify(
    conn: &mut sqlx::MySqlConnection,
    client: &reqwest::Client,
    c: &Config,
    rx: &watch::Receiver<Option<Arc<Snapshot>>>,
) -> Result<()> {
    let now = chrono::Utc::now();
    let from = db::catch_up_start(now, c.catch_up_secs);
    let url = endpoint(&c.ntfy.url, &[&c.ntfy.topic])?;
    for reminder in db::due(conn, c.timezone, from, now)
        .await?
        .into_iter()
        .take(32)
    {
        // Stop the batch when a newer snapshot (or a sync failure) is waiting.
        if !matches!(rx.has_changed(), Ok(false)) {
            break;
        }
        let local = chrono::DateTime::from_timestamp(reminder.at, 0)
            .unwrap()
            .with_timezone(&c.timezone);
        let message = format!(
            "{}\n{}:{} · {}",
            reminder.description,
            reminder.path,
            reminder.line,
            local.format("%Y-%m-%d %H:%M %Z")
        );
        let mut request = client
            .post(url.clone())
            .header("Title", "Obsidian Tasks")
            .header("Content-Type", "text/plain; charset=utf-8")
            .body(message);
        if let Some(token) = &c.ntfy.token {
            request = request.bearer_auth(token);
        }
        match success(request).await {
            Ok(_) => db::mark_sent(conn, &reminder).await?,
            Err(err) => {
                eprintln!("ntfy 发送失败，将在补发窗口内重试: {err:#}");
                break;
            }
        }
    }
    Ok(())
}

async fn run(c: Arc<Config>) -> Result<()> {
    let _mirror_lock = if let Some(root) = &c.vault_dir {
        fs::create_dir_all(root).context("创建专用镜像目录失败")?;
        let lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(root.join(".notifier.lock"))?;
        FileExt::try_lock_exclusive(&lock).context("镜像目录已被另一实例使用")?;
        Some(lock)
    } else {
        None
    };
    let client = config::http_client()?;
    let mut conn = db::connect(&c.mysql).await?;
    db::refresh_next_notices(&mut conn, c.timezone, c.catch_up_secs, true).await?;
    let listener = tokio::net::TcpListener::bind(c.http_bind)
        .await
        .with_context(|| format!("HTTP 服务监听 {} 失败", c.http_bind))?;
    eprintln!("HTTP 数据服务监听于 {}", listener.local_addr()?);
    let app = http::router(db::read_pool(&c.mysql)?, c.timezone);
    let mut api = tokio::spawn(async move { axum::serve(listener, app).await });
    let (tx, mut rx) = watch::channel(None);
    let worker = tokio::spawn(sync_loop(client.clone(), c.clone(), tx));
    let mut term = signal::unix::signal(signal::unix::SignalKind::terminate())?;
    let ctrl_c = signal::ctrl_c();
    tokio::pin!(ctrl_c);
    let mut tick = interval(Duration::from_secs(c.poll_interval_secs));
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut current: Option<Arc<Snapshot>> = None;
    let mut healthy = false;
    loop {
        tokio::select! {
            biased;
            _ = term.recv() => break,
            result = &mut ctrl_c => { result?; break; }
            result = &mut api => {
                result.context("HTTP 任务异常退出")?.context("HTTP 服务异常退出")?;
                bail!("HTTP 服务意外停止");
            }
            result = rx.changed() => {
                result.context("同步工作任务意外退出")?;
                let state = rx.borrow_and_update().clone();
                healthy = state.is_some();
                if let Some(snapshot) = state && current.as_ref().is_none_or(|p| !Arc::ptr_eq(p, &snapshot)) {
                    db::reconcile(&mut conn, &snapshot.tasks, c.timezone, c.catch_up_secs)
                        .await.context("写入 MySQL 快照失败")?;
                    eprintln!("同步完成：{} 条任务", snapshot.tasks.len());
                    current = Some(snapshot);
                }
            }
            _ = tick.tick() => {
                if healthy {
                    notify(&mut conn, &client, &c, &rx).await.context("检查/记录提醒失败")?;
                }
                db::refresh_next_notices(&mut conn, c.timezone, c.catch_up_secs, false)
                    .await.context("刷新下次提醒时间失败")?;
            }
        }
    }
    api.abort();
    // Let any in-flight blocking mirror operation finish before releasing the local lock.
    drop(rx);
    worker.await.context("同步工作任务退出异常")?;
    Ok(())
}

async fn start() -> Result<()> {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    let path = match args.as_slice() {
        [] => "/etc/obsidian-notifier/config.yaml",
        [flag, file] if flag == "--config" => file,
        [flag] if matches!(flag.as_str(), "--help" | "-h") => {
            println!(
                "Usage: obsidian-notifier [--config /path/to/config.yaml | --check-config /path/to/config.yaml]"
            );
            return Ok(());
        }
        [flag, file] if flag == "--check-config" => {
            Config::load(file)?;
            println!("Configuration valid");
            return Ok(());
        }
        _ => bail!(
            "Usage: obsidian-notifier [--config /path/to/config.yaml | --check-config /path/to/config.yaml]"
        ),
    };
    run(Arc::new(Config::load(path)?)).await
}

#[tokio::main]
async fn main() -> std::process::ExitCode {
    match start().await {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("{err:#}");
            std::process::ExitCode::FAILURE
        }
    }
}
