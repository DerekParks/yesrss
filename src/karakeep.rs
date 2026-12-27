use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use reqwest::Method;
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderValue};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{Sqlite, SqliteExecutor, SqlitePool, Transaction};
use url::{Url, form_urlencoded};

use crate::auth::User;
use crate::db::{begin_write, now};
use crate::error::{AppError, AppResult};
use crate::fetch::{Body, parse_http_url};
use crate::state::AppState;

const PAGE_LIMIT: usize = 100;
const MAX_PAGES: usize = 2000;
const MAX_BYTES: usize = 16 * 1024 * 1024;
/// Shorter titles ("Weekly links") are too common to identify an article.
const MIN_TITLE_CHARS: usize = 25;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/karakeep", get(status).post(connect).delete(disconnect))
        .route("/entries/{id}/karakeep", post(save_entry))
}

#[derive(Clone, sqlx::FromRow)]
pub struct Account {
    url: String,
    token: String,
    synced_at: Option<i64>,
    last_error: Option<String>,
}

pub async fn account(db: impl SqliteExecutor<'_>, user_id: i64) -> sqlx::Result<Option<Account>> {
    sqlx::query_as("SELECT url, token, synced_at, last_error FROM karakeep_accounts WHERE user_id = ?")
        .bind(user_id)
        .fetch_optional(db)
        .await
}

pub async fn account_users(db: &SqlitePool) -> sqlx::Result<Vec<i64>> {
    sqlx::query_scalar("SELECT user_id FROM karakeep_accounts").fetch_all(db).await
}

async fn call(state: &AppState, acct: &Account, method: Method, path: &str, body: Option<&Value>) -> AppResult<Value> {
    let url = parse_http_url(&format!("{}/api/v1{path}", acct.url)).map_err(|e| AppError::bad(e.to_string()))?;
    let mut auth = HeaderValue::from_str(&format!("Bearer {}", acct.token))
        .map_err(|_| AppError::bad("that API key contains characters a key cannot have"))?;
    auth.set_sensitive(true);
    let headers = HeaderMap::from_iter([(AUTHORIZATION, auth)]);
    let body = body.map_or(Body::Empty, Body::Json);
    let res = state
        .fetcher
        .request(method, &url, headers, body, MAX_BYTES)
        .await
        .map_err(|e| AppError::bad(format!("could not reach Karakeep: {e}")))?;
    match res.status.as_u16() {
        200..=299 => res.json().ok_or_else(|| AppError::bad("that address did not answer like Karakeep")),
        401 | 403 => Err(AppError::bad("Karakeep rejected the API key")),
        s => Err(AppError::bad(format!("Karakeep answered with status {s}"))),
    }
}

struct Page {
    saves: Vec<Save>,
    next: Option<String>,
}

struct Save {
    id: String,
    url_key: String,
    title_key: Option<String>,
    saved_at: i64,
}

impl Save {
    fn parse(b: &Value) -> Option<Self> {
        let content = &b["content"];
        let title = b["title"].as_str().or(content["title"].as_str()).unwrap_or_default();
        Some(Self {
            id: b["id"].as_str()?.to_owned(),
            url_key: url_key(content["url"].as_str()?)?,
            title_key: title_key(title),
            saved_at: chrono::DateTime::parse_from_rfc3339(b["createdAt"].as_str()?).ok()?.timestamp(),
        })
    }

    async fn insert(&self, tx: &mut Transaction<'static, Sqlite>, user_id: i64) -> sqlx::Result<()> {
        sqlx::query(
            "INSERT INTO karakeep_saves (user_id, bookmark_id, url_key, title_key, saved_at) VALUES (?, ?, ?, ?, ?)
             ON CONFLICT DO NOTHING",
        )
        .bind(user_id)
        .bind(&self.id)
        .bind(&self.url_key)
        .bind(&self.title_key)
        .bind(self.saved_at)
        .execute(&mut **tx)
        .await?;
        Ok(())
    }
}

async fn page(state: &AppState, acct: &Account, limit: usize, cursor: Option<&str>) -> AppResult<Page> {
    let mut path = format!("/bookmarks?limit={limit}&includeContent=false");
    if let Some(c) = cursor {
        path.push_str("&cursor=");
        path.extend(form_urlencoded::byte_serialize(c.as_bytes()));
    }
    let v = call(state, acct, Method::GET, &path, None).await?;
    let list = v["bookmarks"].as_array().ok_or_else(|| AppError::bad("that address did not answer like Karakeep"))?;
    Ok(Page { saves: list.iter().filter_map(Save::parse).collect(), next: v["nextCursor"].as_str().map(str::to_owned) })
}

/// Fetches bookmarks newest first, stopping at the first page with nothing new. Bookmarks
/// deleted in Karakeep are kept here: they were still worth saving once.
pub async fn sync(state: &AppState, user_id: i64) -> AppResult<()> {
    let Some(acct) = account(&state.db, user_id).await? else { return Ok(()) };
    let result = fetch_new(state, &acct, user_id).await;
    let mut tx = begin_write(&state.db).await?;
    // The account may have been disconnected or replaced in the meantime.
    if account(&mut *tx, user_id).await?.is_none_or(|a| a.url != acct.url || a.token != acct.token) {
        return Ok(());
    }
    let error = match &result {
        Ok(saves) => {
            // All pages land in one transaction, so an interrupted first sync starts over
            // instead of leaving a gap behind the newest bookmarks.
            for s in saves {
                s.insert(&mut tx, user_id).await?;
            }
            None
        }
        Err(e) => Some(e.public_message()),
    };
    sqlx::query(
        "UPDATE karakeep_accounts SET last_error = ?1, synced_at = IIF(?1 IS NULL, ?2, synced_at) WHERE user_id = ?3",
    )
    .bind(error)
    .bind(now())
    .bind(user_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    result.map(|_| ())
}

async fn fetch_new(state: &AppState, acct: &Account, user_id: i64) -> AppResult<Vec<Save>> {
    let known: std::collections::HashSet<String> =
        sqlx::query_scalar("SELECT bookmark_id FROM karakeep_saves WHERE user_id = ?")
            .bind(user_id)
            .fetch_all(&state.db)
            .await?
            .into_iter()
            .collect();
    let mut found = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..MAX_PAGES {
        let p = page(state, acct, PAGE_LIMIT, cursor.as_deref()).await?;
        let had_links = !p.saves.is_empty();
        let before = found.len();
        found.extend(p.saves.into_iter().filter(|s| !known.contains(&s.id)));
        // Until the first sync has finished, a known bookmark may be one saved from here.
        let caught_up = acct.synced_at.is_some() && had_links && found.len() == before;
        cursor = p.next;
        if cursor.is_none() || caught_up {
            break;
        }
    }
    Ok(found)
}

/// Reduces a URL to what identifies the article, so that a feed's link and the saved link match.
pub fn url_key(raw: &str) -> Option<String> {
    let url = Url::parse(raw.trim()).ok()?;
    let host = url.host_str()?.to_lowercase();
    let host = ["www.", "m.", "old.", "mobile."].iter().find_map(|p| host.strip_prefix(p)).unwrap_or(&host);
    let path = url.path();
    let youtube = host == "youtube.com";
    let video = if host == "youtu.be" {
        Some(path.trim_matches('/').to_owned())
    } else if youtube && path.starts_with("/shorts/") {
        path.split('/').nth(2).map(str::to_owned)
    } else if youtube && path == "/watch" {
        url.query_pairs().find(|(k, _)| k == "v").map(|(_, v)| v.into_owned())
    } else {
        None
    };
    if let Some(id) = video {
        return Some(format!("youtube.com/watch?v={id}"));
    }

    let path = ["/index.html", "/amp", "/"].iter().find_map(|s| path.strip_suffix(s)).unwrap_or(path);
    let mut query: Vec<_> = url.query_pairs().filter(|(k, _)| !is_tracking(k)).collect();
    query.sort();
    let mut key = format!("{host}{path}");
    if !query.is_empty() {
        key.push('?');
        key.push_str(&form_urlencoded::Serializer::new(String::new()).extend_pairs(query).finish());
    }
    Some(key)
}

fn is_tracking(param: &str) -> bool {
    ["utm_", "mc_", "ref_", "share"].iter().any(|p| param.starts_with(p))
        || ["fbclid", "gclid", "ref", "source", "src", "smid", "si", "feature"].contains(&param)
}

pub fn title_key(title: &str) -> Option<String> {
    let words: Vec<String> =
        title.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(str::to_lowercase).collect();
    let key = words.join(" ");
    (key.chars().count() >= MIN_TITLE_CHARS).then_some(key)
}

async fn status(State(state): State<AppState>, user: User) -> AppResult<Json<Value>> {
    let Some(acct) = account(&state.db, user.id).await? else {
        return Ok(Json(json!({ "account": null })));
    };
    let saves: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM karakeep_saves WHERE user_id = ?")
        .bind(user.id)
        .fetch_one(&state.db)
        .await?;
    let (matched, opened, read, engaged): (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT COUNT(*) FILTER (WHERE r.saved = 1), COUNT(*) FILTER (WHERE e.opened_at IS NOT NULL),
                COUNT(*) FILTER (WHERE r.saved = 0 AND e.opened_at IS NULL), COUNT(*)
         FROM entry_ranks r JOIN entries e ON e.id = r.entry_id WHERE r.engaged = 1 AND e.user_id = ?",
    )
    .bind(user.id)
    .fetch_one(&state.db)
    .await?;
    Ok(Json(json!({ "account": {
        "url": acct.url,
        "synced_at": acct.synced_at,
        "last_error": acct.last_error,
        "saves": saves,
        "matched": matched,
        "opened": opened,
        "read": read,
        "engaged": engaged,
        "needed": crate::ranking::MIN_ENGAGED,
    } })))
}

#[derive(Deserialize)]
struct ConnectBody {
    url: String,
    token: String,
}

async fn connect(State(state): State<AppState>, user: User, Json(b): Json<ConnectBody>) -> AppResult<StatusCode> {
    let url = parse_http_url(&b.url).map_err(|e| AppError::bad(e.to_string()))?;
    let url = url.as_str().trim_end_matches('/').trim_end_matches("/api/v1").to_owned();
    let acct = Account { url, token: b.token.trim().to_owned(), synced_at: None, last_error: None };
    page(&state, &acct, 1, None).await?;
    let mut tx = begin_write(&state.db).await?;
    forget(&mut tx, user.id).await?;
    sqlx::query("INSERT INTO karakeep_accounts (user_id, url, token, created_at) VALUES (?, ?, ?, ?)")
        .bind(user.id)
        .bind(&acct.url)
        .bind(&acct.token)
        .bind(now())
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    state.wake_highlights.notify_one();
    Ok(StatusCode::NO_CONTENT)
}

async fn disconnect(State(state): State<AppState>, user: User) -> AppResult<StatusCode> {
    let mut tx = begin_write(&state.db).await?;
    forget(&mut tx, user.id).await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn forget(tx: &mut Transaction<'static, Sqlite>, user_id: i64) -> sqlx::Result<()> {
    for sql in [
        "DELETE FROM karakeep_accounts WHERE user_id = ?",
        "DELETE FROM karakeep_saves WHERE user_id = ?",
        "DELETE FROM entry_ranks WHERE entry_id IN (SELECT id FROM entries WHERE user_id = ?)",
        "DELETE FROM feed_history WHERE feed_id IN (SELECT id FROM feeds WHERE user_id = ?)",
    ] {
        sqlx::query(sql).bind(user_id).execute(&mut **tx).await?;
    }
    Ok(())
}

async fn save_entry(State(state): State<AppState>, user: User, Path(id): Path<i64>) -> AppResult<StatusCode> {
    let (url, title): (Option<String>, String) =
        sqlx::query_as("SELECT url, title FROM entries WHERE id = ? AND user_id = ?")
            .bind(id)
            .bind(user.id)
            .fetch_one(&state.db)
            .await?;
    let url = url.ok_or_else(|| AppError::bad("this item has no link to save"))?;
    let acct = account(&state.db, user.id)
        .await?
        .ok_or_else(|| AppError::bad("connect Karakeep first (Settings → Karakeep)"))?;
    let body = json!({ "type": "link", "url": url, "title": title });
    let created = call(&state, &acct, Method::POST, "/bookmarks", Some(&body)).await?;
    let mut tx = begin_write(&state.db).await?;
    if let Some(save) = Save::parse(&created) {
        save.insert(&mut tx, user.id).await?;
    }
    sqlx::query(
        "INSERT INTO entry_ranks (entry_id, saved, engaged) VALUES (?, 1, 1)
         ON CONFLICT (entry_id) DO UPDATE SET saved = 1, engaged = 1",
    )
    .bind(id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_keys_ignore_what_does_not_identify_an_article() {
        for (a, b) in [
            ("https://www.a.example/post/?utm_source=rss&b=2&a=1", "http://a.example/post?a=1&b=2"),
            ("https://a.example/post#comments", "https://a.example/post/amp"),
            ("https://youtu.be/abc?si=x", "https://m.youtube.com/watch?v=abc&t=10"),
            ("https://www.youtube.com/shorts/abc", "https://youtube.com/watch?v=abc"),
            ("https://a.example/", "https://a.example/index.html"),
        ] {
            assert_eq!(url_key(a), url_key(b), "{a} {b}");
        }
        assert_ne!(url_key("https://a.example/?p=1"), url_key("https://a.example/?p=2"));
        assert_eq!(url_key("not a url"), None);
    }

    #[test]
    fn only_distinctive_titles_match() {
        assert_eq!(title_key("Weekly links"), None);
        assert_eq!(title_key("Why “zoning” matters – more than ever"), title_key("Why zoning matters: more than ever!"));
    }
}
