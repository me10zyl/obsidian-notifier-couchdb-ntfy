use crate::db::{self, TaskFilter, TaskRecord};
use axum::{
    Json, Router,
    extract::{Query, Request, State},
    http::{HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::Response,
    routing::get,
};
use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use chrono_tz::Tz;
use serde::Deserialize;
use sqlx::MySqlPool;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TaskQuery {
    from: Option<String>,
    to: Option<String>,
    pending: Option<bool>,
    #[serde(default)]
    exclude_recurring: bool,
    status: Option<String>,
}

type ApiError = (StatusCode, &'static str);

impl TaskQuery {
    fn into_filter(self, tz: Tz) -> Result<TaskFilter, ApiError> {
        fn parse_time(value: &str, tz: Tz) -> Option<DateTime<Utc>> {
            if let Ok(at) = DateTime::parse_from_rfc3339(value) {
                return Some(at.to_utc());
            }
            let date = NaiveDate::parse_from_str(value, "%Y-%m-%d").ok()?;
            tz.from_local_datetime(&date.and_hms_opt(0, 0, 0)?)
                .earliest()
                .map(|at| at.to_utc())
        }
        let from = self
            .from
            .as_deref()
            .map(|value| parse_time(value, tz).ok_or((StatusCode::BAD_REQUEST, "无效的 from 时间")))
            .transpose()?;
        let to = self
            .to
            .as_deref()
            .map(|value| parse_time(value, tz).ok_or((StatusCode::BAD_REQUEST, "无效的 to 时间")))
            .transpose()?;
        if from.zip(to).is_some_and(|(from, to)| from >= to) {
            return Err((StatusCode::BAD_REQUEST, "from 必须早于 to"));
        }
        let status = self.status.map(|status| status.to_ascii_uppercase());
        if status
            .as_deref()
            .is_some_and(|s| !matches!(s, "TODO" | "IN_PROGRESS" | "DONE" | "CANCELLED"))
        {
            return Err((StatusCode::BAD_REQUEST, "无效的任务状态"));
        }
        Ok(TaskFilter {
            from,
            to,
            pending: self.pending,
            exclude_recurring: self.exclude_recurring,
            status,
        })
    }
}

pub fn router(pool: MySqlPool, tz: Tz) -> Router {
    Router::new()
        .route(
            "/tasks",
            get(list_tasks).options(|| async { StatusCode::NO_CONTENT }),
        )
        .layer(middleware::from_fn(obsidian_cors))
        .with_state((pool, tz))
}

async fn obsidian_cors(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("app://obsidian.md"),
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static("GET, OPTIONS"),
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static("Content-Type, Authorization"),
    );
    response
}

async fn list_tasks(
    State((pool, tz)): State<(MySqlPool, Tz)>,
    Query(query): Query<TaskQuery>,
) -> Result<Json<Vec<TaskRecord>>, ApiError> {
    let filter = query.into_filter(tz)?;
    db::list_tasks(&pool, tz, filter)
        .await
        .map(Json)
        .map_err(|err| {
            eprintln!("查询任务失败: {err:#}");
            (StatusCode::SERVICE_UNAVAILABLE, "查询任务失败")
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn endpoint_handles_preflight_and_invalid_filters_before_querying_database() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let pool = sqlx::mysql::MySqlPoolOptions::new()
            .connect_lazy("mysql://127.0.0.1:1/test")
            .unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, router(pool, chrono_tz::Asia::Shanghai))
                .await
                .unwrap();
        });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let response = client
            .request(reqwest::Method::OPTIONS, format!("http://{addr}/tasks"))
            .header(header::ORIGIN, "app://obsidian.md")
            .header(header::ACCESS_CONTROL_REQUEST_METHOD, "GET")
            .header(
                header::ACCESS_CONTROL_REQUEST_HEADERS,
                "content-type, authorization",
            )
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert_eq!(
            response.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN],
            "app://obsidian.md"
        );
        assert_eq!(
            response.headers()[header::ACCESS_CONTROL_ALLOW_METHODS],
            "GET, OPTIONS"
        );
        assert_eq!(
            response.headers()[header::ACCESS_CONTROL_ALLOW_HEADERS],
            "Content-Type, Authorization"
        );
        for query in [
            "pending=yes",
            "status=nope",
            "from=bad",
            "from=2026-08-02&to=2026-08-01",
        ] {
            let response = client
                .get(format!("http://{addr}/tasks?{query}"))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{query}");
            assert_eq!(
                response.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN],
                "app://obsidian.md"
            );
        }
        server.abort();
    }

    #[test]
    fn dates_use_configured_timezone_and_filters_preserve_false() {
        let filter = TaskQuery {
            from: Some("2026-08-01".into()),
            to: Some("2026-08-01T10:00:00+08:00".into()),
            pending: Some(false),
            exclude_recurring: true,
            status: Some("done".into()),
        }
        .into_filter(chrono_tz::Asia::Shanghai)
        .unwrap();
        assert_eq!(
            filter.from,
            Utc.with_ymd_and_hms(2026, 7, 31, 16, 0, 0).single()
        );
        assert_eq!(
            filter.to,
            Utc.with_ymd_and_hms(2026, 8, 1, 2, 0, 0).single()
        );
        assert_eq!(filter.pending, Some(false));
        assert!(filter.exclude_recurring);
        assert_eq!(filter.status.as_deref(), Some("DONE"));
    }
}
