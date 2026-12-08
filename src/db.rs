use crate::{
    config::Mysql,
    tasks::{Repeat, Task, due_slots, next_slot},
};
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, FixedOffset, NaiveDate, NaiveDateTime, NaiveTime, Utc};
use chrono_tz::Tz;
use sqlx::{
    Connection, MySql, MySqlConnection, MySqlPool, QueryBuilder, Row, mysql::MySqlPoolOptions,
};
use std::collections::{HashMap, HashSet};
use std::time::Duration;

pub async fn connect(config: &Mysql) -> Result<MySqlConnection> {
    let database = config.database_identifier()?;
    let options = config.connection_options()?;
    let mut conn = MySqlConnection::connect_with(&options)
        .await
        .context("连接 MySQL 失败")?;
    // These statements are sent directly, with a validated and quoted identifier.
    sqlx::raw_sql(&format!(
        "CREATE DATABASE IF NOT EXISTS {database} CHARACTER SET utf8mb4"
    ))
    .execute(&mut conn)
    .await
    .context("创建 MySQL 数据库失败，请检查 CREATE 权限")?;
    sqlx::raw_sql(&format!("USE {database}"))
        .execute(&mut conn)
        .await
        .context("选择 MySQL 数据库失败")?;
    // Use the same connection for all work; dropping it also releases this lock.
    let locked: Option<i64> = sqlx::query_scalar(
        "SELECT GET_LOCK(CONCAT('obsidian-notifier:', LEFT(SHA2(DATABASE(),256),40)), 0)",
    )
    .fetch_one(&mut conn)
    .await?;
    ensure!(
        locked == Some(1),
        "该 MySQL 数据库已被另一实例使用，或未指定数据库"
    );
    for stmt in include_str!("../sql/schema.sql")
        .split(';')
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        sqlx::raw_sql(stmt)
            .execute(&mut conn)
            .await
            .context("初始化 MySQL 表失败")?;
    }
    let column: Option<String> = sqlx::query_scalar("SELECT column_name FROM information_schema.columns WHERE table_schema = DATABASE() AND table_name = 'obsidian_tasks' AND column_name = 'next_notice_time'")
        .fetch_optional(&mut conn).await.context("检查 next_notice_time 列失败")?;
    if column.is_none() {
        sqlx::query("ALTER TABLE obsidian_tasks ADD COLUMN next_notice_time DATETIME NULL")
            .execute(&mut conn)
            .await
            .context("添加 next_notice_time 列失败")?;
    }
    Ok(conn)
}

pub fn read_pool(config: &Mysql) -> Result<MySqlPool> {
    let options = config.connection_options()?.database(&config.database);
    Ok(MySqlPoolOptions::new()
        .max_connections(4)
        .acquire_timeout(Duration::from_secs(5))
        .connect_lazy_with(options))
}

pub async fn reconcile(
    conn: &mut MySqlConnection,
    tasks: &[Task],
    tz: Tz,
    catch_up_secs: i64,
) -> Result<()> {
    let mut tx = conn.begin().await?;
    sqlx::query("UPDATE obsidian_tasks SET active = FALSE WHERE active = TRUE")
        .execute(&mut *tx)
        .await?;
    for t in tasks {
        sqlx::query(r#"INSERT INTO obsidian_tasks
            (id, note_path, line_no, status, description, task_time, start_date, scheduled_date, due_date, recurrence, active)
            VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, TRUE)
            ON DUPLICATE KEY UPDATE note_path = ?, line_no = ?, status = ?, description = ?, task_time = ?,
            start_date = ?, scheduled_date = ?, due_date = ?, recurrence = ?, active = TRUE"#)
            .bind(&t.id).bind(&t.path).bind(t.line as u64).bind(t.status).bind(&t.description)
            .bind(t.time).bind(t.dates[0]).bind(t.dates[1]).bind(t.dates[2]).bind(&t.recurrence)
            .bind(&t.path).bind(t.line as u64).bind(t.status).bind(&t.description)
            .bind(t.time).bind(t.dates[0]).bind(t.dates[1]).bind(t.dates[2]).bind(&t.recurrence)
            .execute(&mut *tx).await?;
    }
    sqlx::query("DELETE FROM obsidian_tasks WHERE active = FALSE")
        .execute(&mut *tx)
        .await?;
    update_next_notices(&mut tx, tz, catch_up_secs, true).await?;
    tx.commit().await?;
    Ok(())
}

#[derive(serde::Serialize)]
pub struct TaskRecord {
    pub note_path: String,
    pub line_no: u64,
    pub status: String,
    pub description: String,
    pub task_time: String,
    pub start_date: Option<NaiveDate>,
    pub scheduled_date: Option<NaiveDate>,
    pub due_date: Option<NaiveDate>,
    pub recurrence: Option<String>,
    pub next_notice_time: Option<DateTime<FixedOffset>>,
}

pub struct TaskFilter {
    pub from: Option<DateTime<Utc>>,
    pub to: Option<DateTime<Utc>>,
    pub pending: Option<bool>,
    pub exclude_recurring: bool,
    pub status: Option<String>,
}

pub async fn list_tasks(pool: &MySqlPool, tz: Tz, filter: TaskFilter) -> Result<Vec<TaskRecord>> {
    let mut query = QueryBuilder::<MySql>::new(
        "SELECT note_path, line_no, status, description, task_time, start_date, scheduled_date, due_date, recurrence, next_notice_time FROM obsidian_tasks WHERE active = TRUE",
    );
    if let Some(from) = filter.from {
        query
            .push(" AND next_notice_time >= ")
            .push_bind(from.naive_utc());
    }
    if let Some(to) = filter.to {
        query
            .push(" AND next_notice_time < ")
            .push_bind(to.naive_utc());
    }
    if let Some(pending) = filter.pending {
        query.push(if pending {
            " AND next_notice_time IS NOT NULL"
        } else {
            " AND next_notice_time IS NULL"
        });
    }
    if filter.exclude_recurring {
        query.push(" AND recurrence IS NULL");
    }
    if let Some(status) = filter.status {
        query.push(" AND status = ").push_bind(status);
    }
    query.push(" ORDER BY next_notice_time IS NULL, next_notice_time, note_path, line_no, id");
    let rows = query.build().fetch_all(pool).await?;
    rows.into_iter()
        .map(|row| {
            Ok(TaskRecord {
                note_path: row.try_get("note_path")?,
                line_no: row.try_get("line_no")?,
                status: row.try_get("status")?,
                description: row.try_get("description")?,
                task_time: row
                    .try_get::<NaiveTime, _>("task_time")?
                    .format("%H:%M")
                    .to_string(),
                start_date: row.try_get("start_date")?,
                scheduled_date: row.try_get("scheduled_date")?,
                due_date: row.try_get("due_date")?,
                recurrence: row.try_get("recurrence")?,
                next_notice_time: row
                    .try_get::<Option<NaiveDateTime>, _>("next_notice_time")?
                    .map(|at| at.and_utc().with_timezone(&tz).fixed_offset()),
            })
        })
        .collect()
}

pub async fn refresh_next_notices(
    conn: &mut MySqlConnection,
    tz: Tz,
    catch_up_secs: i64,
    full: bool,
) -> Result<()> {
    let mut tx = conn.begin().await?;
    update_next_notices(&mut tx, tz, catch_up_secs, full).await?;
    tx.commit().await?;
    Ok(())
}

async fn update_next_notices(
    conn: &mut MySqlConnection,
    tz: Tz,
    catch_up_secs: i64,
    full: bool,
) -> Result<()> {
    let now = Utc::now();
    let from = catch_up_start(now, catch_up_secs);
    if full {
        sqlx::query("UPDATE obsidian_tasks SET next_notice_time = NULL WHERE status <> 'TODO' AND next_notice_time IS NOT NULL")
            .execute(&mut *conn).await?;
    }
    let mut query = QueryBuilder::<MySql>::new(
        "SELECT id, task_time, start_date, scheduled_date, due_date, recurrence, next_notice_time FROM obsidian_tasks WHERE active = TRUE AND status = 'TODO'",
    );
    if !full {
        // Only eligible or expired entries could change since the last refresh.
        query
            .push(" AND next_notice_time <= ")
            .push_bind(now.naive_utc());
    }
    let rows = query.build().fetch_all(&mut *conn).await?;
    if rows.is_empty() {
        return Ok(());
    }
    let mut sent: HashMap<Vec<u8>, HashSet<i64>> = HashMap::new();
    for (id, at) in sqlx::query_as(
        "SELECT task_id, scheduled_at FROM obsidian_reminders WHERE scheduled_at >= ?",
    )
    .bind(from.timestamp())
    .fetch_all(&mut *conn)
    .await?
    {
        sent.entry(id).or_default().insert(at);
    }
    for row in rows {
        let id: Vec<u8> = row.try_get("id")?;
        let time = row.try_get("task_time")?;
        let dates = [
            row.try_get("start_date")?,
            row.try_get("scheduled_date")?,
            row.try_get("due_date")?,
        ];
        let recurrence: Option<String> = row.try_get("recurrence")?;
        let repeat = recurrence.as_deref().and_then(Repeat::parse);
        let mut next = next_slot(dates, time, repeat, tz, from);
        while let Some(at) = next {
            if !sent
                .get(&id)
                .is_some_and(|slots| slots.contains(&at.timestamp()))
            {
                break;
            }
            next = next_slot(dates, time, repeat, tz, at + chrono::TimeDelta::seconds(1));
        }
        let next = next.map(|at| at.naive_utc());
        if next != row.try_get::<Option<NaiveDateTime>, _>("next_notice_time")? {
            sqlx::query("UPDATE obsidian_tasks SET next_notice_time = ? WHERE id = ?")
                .bind(next)
                .bind(id)
                .execute(&mut *conn)
                .await?;
        }
    }
    Ok(())
}

pub fn catch_up_start(now: DateTime<Utc>, catch_up_secs: i64) -> DateTime<Utc> {
    // The reminder ledger stores Unix seconds.
    DateTime::from_timestamp(now.timestamp() - catch_up_secs, 0).unwrap()
}

pub struct Reminder {
    pub id: Vec<u8>,
    pub at: i64,
    pub description: String,
    pub path: String,
    pub line: u64,
}

pub async fn due(
    conn: &mut MySqlConnection,
    tz: Tz,
    from: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Result<Vec<Reminder>> {
    let to_date = now.with_timezone(&tz).date_naive();
    let from_date = from.with_timezone(&tz).date_naive();
    let rows = sqlx::query(r#"SELECT id, note_path, line_no, description, task_time, start_date, scheduled_date, due_date, recurrence
        FROM obsidian_tasks WHERE active = TRUE AND status = 'TODO'
        AND ((start_date BETWEEN ? AND ?) OR (scheduled_date BETWEEN ? AND ?) OR (due_date BETWEEN ? AND ?)
        OR (recurrence IS NOT NULL AND (start_date <= ? OR scheduled_date <= ? OR due_date <= ?)))"#)
        .bind(from_date).bind(to_date).bind(from_date).bind(to_date).bind(from_date).bind(to_date)
        .bind(to_date).bind(to_date).bind(to_date).fetch_all(&mut *conn).await?;
    let sent: std::collections::HashSet<(Vec<u8>, i64)> = sqlx::query_as(
        "SELECT task_id, scheduled_at FROM obsidian_reminders WHERE scheduled_at BETWEEN ? AND ?",
    )
    .bind(from.timestamp())
    .bind(now.timestamp())
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .collect();
    let mut result = Vec::new();
    for row in rows {
        let id: Vec<u8> = row.try_get("id")?;
        let dates: [Option<NaiveDate>; 3] = [
            row.try_get("start_date")?,
            row.try_get("scheduled_date")?,
            row.try_get("due_date")?,
        ];
        let time: NaiveTime = row.try_get("task_time")?;
        let rule: Option<String> = row.try_get("recurrence")?;
        for at in due_slots(
            dates,
            time,
            rule.as_deref().and_then(Repeat::parse),
            tz,
            from,
            now,
        ) {
            if !sent.contains(&(id.clone(), at)) {
                result.push(Reminder {
                    id: id.clone(),
                    at,
                    description: row.try_get("description")?,
                    path: row.try_get("note_path")?,
                    line: row.try_get("line_no")?,
                });
            }
        }
    }
    result.sort_by(|a, b| (a.at, &a.id).cmp(&(b.at, &b.id)));
    Ok(result)
}

pub async fn mark_sent(conn: &mut MySqlConnection, reminder: &Reminder) -> Result<()> {
    sqlx::query("INSERT INTO obsidian_reminders (task_id, scheduled_at) VALUES (?, ?)")
        .bind(&reminder.id)
        .bind(reminder.at)
        .execute(conn)
        .await?;
    Ok(())
}
