//! Picks a few articles a day that look like the ones the user reads here. Karakeep bookmarks,
//! where there are any, count as well.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use axum::extract::State;
use axum::routing::get;
use axum::{Json, Router};
use chrono::{DateTime, Datelike, Local};
use serde_json::{Value, json};

use crate::auth::User;
use crate::db::{begin_write, now};
use crate::error::AppResult;
use crate::karakeep::{self, title_key, url_key};
use crate::ranking::{self, Doc, FeedCounts, Ranked};
use crate::state::AppState;

pub const PICKS_PER_DAY: usize = 10;
pub const PICKS_PER_FEED: usize = 2;
/// Slow days get fewer picks. In a six-week backtest this dropped a fifth of the picks
/// and none of the ones that were saved.
const MIN_SCORE: f64 = -0.75;
const DAY: i64 = 24 * 60 * 60;
/// How long a pick stays in the list, and how long an unread article has to be read
/// before the ranking treats it as passed over.
const WINDOW: i64 = 7 * DAY;
/// An article that was marked as read can still be opened or saved for this long.
const GRACE: i64 = DAY;
/// About 240 words a minute.
const CHARS_PER_SECOND: i64 = 24;
/// Half of an article's reading time counts as reading it, within these bounds.
const READ_SECONDS: (i64, i64) = (15, 60);
const EVERY: Duration = Duration::from_secs(30 * 60);

pub fn spawn(state: AppState) {
    tokio::spawn(async move {
        loop {
            match sqlx::query_scalar("SELECT id FROM users").fetch_all(&state.db).await {
                Ok(users) => {
                    for user_id in users {
                        if let Err(e) = update(&state, user_id).await {
                            tracing::error!(user_id, error = %e, "updating highlights failed");
                        }
                    }
                }
                Err(e) => tracing::error!(error = %e, "listing users failed"),
            }
            tokio::select! {
                _ = tokio::time::sleep(EVERY) => {}
                _ = state.wake_highlights.notified() => {}
            }
        }
    });
}

pub fn router() -> Router<AppState> {
    Router::new().route("/highlights", get(status))
}

/// What the ranking has to go on, as of its last run.
async fn status(State(state): State<AppState>, user: User) -> AppResult<Json<Value>> {
    let (opened, starred, read, engaged): (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT COUNT(*) FILTER (WHERE e.opened_at IS NOT NULL), COUNT(*) FILTER (WHERE e.is_starred = 1),
                COUNT(*) FILTER (WHERE r.saved = 0 AND e.is_starred = 0 AND e.opened_at IS NULL), COUNT(*)
         FROM entry_ranks r JOIN entries e ON e.id = r.entry_id WHERE r.engaged = 1 AND e.user_id = ?",
    )
    .bind(user.id)
    .fetch_one(&state.db)
    .await?;
    Ok(Json(json!({
        "opened": opened,
        "starred": starred,
        "read": read,
        "engaged": engaged,
        "needed": ranking::MIN_ENGAGED,
    })))
}

/// Fetches new Karakeep bookmarks, if an account is connected, and picks highlights again.
pub async fn update(state: &AppState, user_id: i64) -> AppResult<()> {
    if let Err(e) = karakeep::sync(state, user_id).await {
        tracing::warn!(user_id, error = %e, "Karakeep sync failed");
    }
    refresh(state, user_id).await
}

#[derive(sqlx::FromRow)]
struct Row {
    id: i64,
    feed_id: i64,
    url: Option<String>,
    title: String,
    body: String,
    created_at: i64,
    published_at: i64,
    is_read: bool,
    read_at: Option<i64>,
    opened: bool,
    starred: bool,
    read_seconds: i64,
    chars: i64,
    day: Option<i64>,
    pick: bool,
    locked: bool,
}

struct Candidate {
    id: i64,
    feed_id: i64,
    day: i64,
    /// Fresh when it arrived, rather than part of a new subscription's back catalogue.
    fresh: bool,
    recent: bool,
    handled: bool,
    saved: bool,
    engaged: bool,
    pick: bool,
    /// A preview from a feed the user doesn't pay for.
    locked: bool,
}

fn local_day(ts: i64) -> i64 {
    let t = DateTime::from_timestamp(ts, 0).unwrap_or_default();
    i64::from(t.with_timezone(&Local).num_days_from_ce())
}

fn spent_long_enough(seconds: i64, chars: i64) -> bool {
    seconds >= (chars / CHARS_PER_SECOND / 2).clamp(READ_SECONDS.0, READ_SECONDS.1)
}

async fn refresh(state: &AppState, user_id: i64) -> AppResult<()> {
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT e.id, e.feed_id, e.url, e.title, COALESCE(substr(t.body, 1, 3000), '') AS body, e.created_at,
                e.published_at, e.is_read, e.read_at, e.opened_at IS NOT NULL AS opened, e.is_starred AS starred, e.read_seconds,
                COALESCE(length(t.body), 0) AS chars, r.day, COALESCE(r.pick, 0) AS pick,
                e.is_preview AND NOT f.paid AS locked
         FROM entries e JOIN feeds f ON f.id = e.feed_id LEFT JOIN entries_fts t ON t.rowid = e.id LEFT JOIN entry_ranks r ON r.entry_id = e.id
         WHERE e.user_id = ?",
    )
    .bind(user_id)
    .fetch_all(&state.db)
    .await?;
    let history: Vec<(i64, u32, u32)> = sqlx::query_as(
        "SELECT h.feed_id, h.seen, h.engaged FROM feed_history h JOIN feeds f ON f.id = h.feed_id WHERE f.user_id = ?",
    )
    .bind(user_id)
    .fetch_all(&state.db)
    .await?;
    let history = history.into_iter().map(|(id, seen, engaged)| (id, FeedCounts { seen, engaged })).collect();
    let saves: Vec<(String, Option<String>)> =
        sqlx::query_as("SELECT url_key, title_key FROM karakeep_saves WHERE user_id = ?")
            .bind(user_id)
            .fetch_all(&state.db)
            .await?;

    let t = now();
    let (mut picked, ranks) = tokio::task::spawn_blocking(move || rank_rows(rows, &history, saves, t))
        .await
        .map_err(anyhow::Error::from)?;
    choose(&mut picked, &ranks, local_day(t));

    let mut tx = begin_write(&state.db).await?;
    sqlx::query("DELETE FROM entry_ranks WHERE entry_id IN (SELECT id FROM entries WHERE user_id = ?)")
        .bind(user_id)
        .execute(&mut *tx)
        .await?;
    for (c, r) in picked.iter().zip(&ranks).filter(|(c, _)| c.recent || c.engaged) {
        // The entry may have been deleted while the ranking ran.
        sqlx::query(
            "INSERT INTO entry_ranks (entry_id, day, score, pick, saved, engaged, feed_engaged, feed_seen, terms)
             SELECT id, ?, ?, ?, ?, ?, ?, ?, ? FROM entries WHERE id = ?",
        )
        .bind(c.day)
        .bind(r.score)
        .bind(c.pick)
        .bind(c.saved)
        .bind(c.engaged)
        .bind(r.feed.engaged)
        .bind(r.feed.seen)
        .bind(r.terms.join(", "))
        .bind(c.id)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

fn rank_rows(
    rows: Vec<Row>,
    history: &HashMap<i64, FeedCounts>,
    saves: Vec<(String, Option<String>)>,
    now: i64,
) -> (Vec<Candidate>, Vec<Ranked>) {
    let (urls, titles): (HashSet<String>, Vec<Option<String>>) = saves.into_iter().unzip();
    let titles: HashSet<String> = titles.into_iter().flatten().collect();
    let mut docs = Vec::with_capacity(rows.len());
    let mut candidates = Vec::with_capacity(rows.len());
    // Days the ranking has not covered yet keep `day` empty, so they can still be filled in.
    let ranked_days: HashSet<i64> = rows.iter().filter_map(|r| r.day).collect();
    for r in rows {
        let saved = r.url.as_deref().and_then(url_key).is_some_and(|k| urls.contains(&k))
            || title_key(&r.title).is_some_and(|k| titles.contains(&k));
        let engaged = saved || r.starred || r.opened || spent_long_enough(r.read_seconds, r.chars);
        let recent = r.created_at >= now - WINDOW;
        let day = local_day(r.created_at);
        candidates.push(Candidate {
            id: r.id,
            feed_id: r.feed_id,
            day,
            fresh: r.published_at >= r.created_at - WINDOW,
            recent,
            // Reading, starring or saving something must not pull a replacement into the list.
            handled: r.is_read || saved || r.starred || (day < local_day(now) - 1 && ranked_days.contains(&day)),
            saved,
            engaged,
            pick: r.pick,
            locked: r.locked,
        });
        docs.push(Doc {
            feed_id: r.feed_id,
            title: r.title,
            body: r.body,
            engaged,
            settled: !recent || r.read_at.is_some_and(|t| t < now - GRACE),
            age_days: (now - r.published_at) as f64 / DAY as f64,
        });
    }
    let ranks = ranking::rank(&docs, history).unwrap_or_default();
    if ranks.is_empty() {
        let none = Ranked { score: 0.0, feed: FeedCounts::default(), terms: Vec::new() };
        for c in &mut candidates {
            c.fresh = false;
        }
        return (candidates, vec![none; docs.len()]);
    }
    (candidates, ranks)
}

fn choose(candidates: &mut [Candidate], ranks: &[Ranked], today: i64) {
    // Picks from finished days are settled; today's and yesterday's can still change.
    let settled = |c: &Candidate| c.pick && c.day < today - 1;
    // Settled picks that are locked stay, hidden by the `highlights` view, in case the feed is paid for later.
    let mut order: Vec<usize> = (0..candidates.len())
        .filter(|&i| {
            let c = &candidates[i];
            c.recent
                && (!c.locked || settled(c))
                && (c.pick || (c.fresh && !c.handled && ranks[i].score >= MIN_SCORE))
        })
        .collect();
    order.sort_by(|&a, &b| {
        settled(&candidates[b]).cmp(&settled(&candidates[a])).then(ranks[b].score.total_cmp(&ranks[a].score))
    });
    for c in candidates.iter_mut() {
        c.pick = false;
    }
    let mut per_day: HashMap<i64, usize> = HashMap::new();
    let mut per_feed: HashMap<(i64, i64), usize> = HashMap::new();
    for i in order {
        let c = &mut candidates[i];
        let day = per_day.entry(c.day).or_default();
        let feed = per_feed.entry((c.day, c.feed_id)).or_default();
        if *day < PICKS_PER_DAY && *feed < PICKS_PER_FEED {
            c.pick = true;
            *day += 1;
            *feed += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TODAY: i64 = 100;

    fn candidate(id: i64, feed_id: i64) -> Candidate {
        Candidate { id, feed_id, day: TODAY, fresh: true, recent: true, handled: false, saved: false, engaged: false, pick: false, locked: false }
    }

    fn picks(c: &mut [Candidate], scores: &[f64]) -> Vec<i64> {
        let ranks: Vec<Ranked> = scores
            .iter()
            .map(|&score| Ranked { score, feed: FeedCounts::default(), terms: Vec::new() })
            .collect();
        choose(c, &ranks, TODAY);
        c.iter().filter(|c| c.pick).map(|c| c.id).collect()
    }

    #[test]
    fn longer_articles_need_longer_to_count_as_read() {
        let at = |chars| (0..).find(|&s| spent_long_enough(s, chars)).unwrap();
        assert_eq!([at(0), at(300), at(1_440), at(100_000)], [15, 15, 30, 60]);
    }

    #[test]
    fn caps_each_feed_and_each_day() {
        let mut c: Vec<Candidate> = (0..5).map(|i| candidate(i, 1)).chain((5..20).map(|i| candidate(i, i))).collect();
        let scores: Vec<f64> = (0..20).map(|i| 20.0 - f64::from(i)).collect();
        assert_eq!(picks(&mut c, &scores), [0, 1, 5, 6, 7, 8, 9, 10, 11, 12]);
    }

    #[test]
    fn handled_articles_keep_their_slot_but_never_gain_one() {
        let mut c: Vec<Candidate> = (0..12).map(|i| candidate(i, i)).collect();
        c[0].handled = true;
        c[1].handled = true;
        c[1].pick = true;
        let scores: Vec<f64> = (0..12).map(|i| 12.0 - f64::from(i)).collect();
        assert_eq!(picks(&mut c, &scores), [1, 2, 3, 4, 5, 6, 7, 8, 9, 10]);
    }

    #[test]
    fn locked_previews_make_room_for_something_readable() {
        let mut c: Vec<Candidate> = (0..12).map(|i| candidate(i, i)).collect();
        c[0].locked = true;
        c[1].locked = true;
        c[1].pick = true;
        let scores: Vec<f64> = (0..12).map(|i| 12.0 - f64::from(i)).collect();
        assert_eq!(picks(&mut c, &scores), [2, 3, 4, 5, 6, 7, 8, 9, 10, 11]);
    }

    #[test]
    fn back_catalogue_and_poor_matches_are_never_picked() {
        let mut c = vec![candidate(1, 1), Candidate { fresh: false, ..candidate(2, 2) }, candidate(3, 3)];
        assert_eq!(picks(&mut c, &[0.0, 5.0, -2.0]), [1]);
    }
}
