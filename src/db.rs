use crate::{
    config::Mysql,
    tasks::{Repeat, Task, due_slots},
};
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, NaiveDate, NaiveTime, Utc};
use chrono_tz::Tz;
use sqlx::{Connection, MySqlConnection, Row};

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
    Ok(conn)
}

pub async fn reconcile(conn: &mut MySqlConnection, tasks: &[Task]) -> Result<()> {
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
    tx.commit().await?;
    Ok(())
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
