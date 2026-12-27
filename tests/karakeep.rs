use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use yesrss::config::Config;
use yesrss::db::now;
use yesrss::state::AppState;
use yesrss::{feeds, highlights};

const KEY: &str = "ak2_secret";
const DAY: i64 = 24 * 60 * 60;

struct TestApp {
    app: Router,
    state: AppState,
    cookie: String,
    user: i64,
    _dir: tempfile::TempDir,
}

impl TestApp {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db = yesrss::db::connect(&dir.path().join("test.db")).await.unwrap();
        let cfg = Config { allow_private_networks: true, ..Config::default() };
        let state = AppState::new(db, cfg).unwrap();
        let mut t = Self { app: yesrss::web::app(state.clone()), state, cookie: String::new(), user: 0, _dir: dir };
        let req = t.request(Method::POST, "/api/setup", Some(json!({"username": "reader", "password": "hunter2hunter2"})));
        let res = t.app.clone().oneshot(req).await.unwrap();
        let set = res.headers()[header::SET_COOKIE].to_str().unwrap();
        t.cookie = set.split(';').next().unwrap().to_owned();
        t.user = sqlx::query_scalar("SELECT id FROM users").fetch_one(&t.state.db).await.unwrap();
        t
    }

    fn request(&self, m: Method, uri: &str, body: Option<Value>) -> Request<Body> {
        let b = Request::builder().method(m).uri(uri).header("x-yesrss", "1").header(header::COOKIE, &self.cookie);
        match body {
            Some(v) => b.header(header::CONTENT_TYPE, "application/json").body(Body::from(v.to_string())),
            None => b.body(Body::empty()),
        }
        .unwrap()
    }

    async fn call(&self, m: Method, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
        let res = self.app.clone().oneshot(self.request(m, uri, body)).await.unwrap();
        let status = res.status();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }

    async fn get(&self, uri: &str) -> Value {
        let (status, v) = self.call(Method::GET, uri, None).await;
        assert_eq!(status, StatusCode::OK, "{uri}: {v}");
        v
    }

    async fn feed(&self, name: &str) -> i64 {
        sqlx::query_scalar("INSERT INTO feeds (user_id, url, title, last_success_at, created_at) VALUES (?, ?, ?, ?, 0) RETURNING id")
            .bind(self.user)
            .bind(format!("https://{name}.example/feed"))
            .bind(name)
            .bind(now())
            .fetch_one(&self.state.db)
            .await
            .unwrap()
    }

    async fn entry(&self, feed: i64, slug: &str, age_days: i64) -> i64 {
        let at = now() - age_days * DAY;
        sqlx::query_scalar(
            "INSERT INTO entries (user_id, feed_id, guid, url, title, content, snippet, content_hash, published_at, created_at, last_seen_at, is_read)
             VALUES (?1, ?2, ?3, ?4, ?5, '<p>words</p>', 'words', '', ?6, ?6, ?6, ?7) RETURNING id",
        )
        .bind(self.user)
        .bind(feed)
        .bind(slug)
        .bind(format!("https://www.site.example/{slug}?utm_source=rss"))
        .bind(format!("Post {slug}"))
        .bind(at)
        .bind(age_days > 7)
        .fetch_one(&self.state.db)
        .await
        .unwrap()
    }

    async fn highlights(&self) -> Vec<i64> {
        let v = self.get("/api/entries?highlights=true").await;
        v["entries"].as_array().unwrap().iter().map(|e| e["id"].as_i64().unwrap()).collect()
    }

    async fn connect(&self, url: &str, token: &str) -> StatusCode {
        self.call(Method::POST, "/api/karakeep", Some(json!({"url": url, "token": token}))).await.0
    }

    async fn update(&self) {
        highlights::update(&self.state, self.user).await.unwrap();
    }

    /// One feed the user saves from, one they never do, each with old and new posts.
    async fn library(&self, bookmarks: &Bookmarks) -> (Vec<i64>, Vec<i64>) {
        let (liked, ignored) = (self.feed("liked").await, self.feed("ignored").await);
        for i in 0..8 {
            self.entry(liked, &format!("liked-old-{i}"), 20).await;
            self.entry(ignored, &format!("ignored-old-{i}"), 20).await;
        }
        let links = (0..6).map(|i| bookmark(&format!("b{i}"), &format!("http://site.example/liked-old-{i}/")));
        let note = json!({"id": "note", "createdAt": "2026-01-01T00:00:00.000Z", "content": {"type": "text", "text": "hi"}});
        bookmarks.lock().unwrap().extend(links.chain([note]));
        let mut new = (Vec::new(), Vec::new());
        for i in 0..3 {
            new.0.push(self.entry(liked, &format!("liked-new-{i}"), 0).await);
            new.1.push(self.entry(ignored, &format!("ignored-new-{i}"), 0).await);
        }
        new
    }
}

/// Newest first, as Karakeep lists them.
type Bookmarks = Arc<Mutex<Vec<Value>>>;

fn bookmark(id: &str, url: &str) -> Value {
    json!({"id": id, "createdAt": "2026-01-01T00:00:00.000Z", "title": null, "content": {"type": "link", "url": url, "title": "x"}})
}

/// Serves two bookmarks a page, whatever limit is asked for.
async fn karakeep() -> (MockServer, Bookmarks) {
    let server = MockServer::start().await;
    let bookmarks = Bookmarks::default();
    let authorized = |r: &wiremock::Request| r.headers.get("authorization").is_some_and(|v| v == &format!("Bearer {KEY}"));
    let list = bookmarks.clone();
    Mock::given(method("GET"))
        .and(path("/api/v1/bookmarks"))
        .respond_with(move |r: &wiremock::Request| {
            if !authorized(r) {
                return ResponseTemplate::new(401).set_body_string("Unauthorized");
            }
            let at: usize = r.url.query_pairs().find(|(k, _)| k == "cursor").map_or(0, |(_, v)| v.parse().unwrap());
            let list = list.lock().unwrap();
            let next = (at + 2 < list.len()).then(|| (at + 2).to_string());
            let page: Vec<_> = list.iter().skip(at).take(2).collect();
            ResponseTemplate::new(200).set_body_json(json!({"bookmarks": page, "nextCursor": next}))
        })
        .mount(&server)
        .await;
    let list = bookmarks.clone();
    Mock::given(method("POST"))
        .and(path("/api/v1/bookmarks"))
        .respond_with(move |r: &wiremock::Request| {
            let body: Value = r.body_json().unwrap();
            assert_eq!(body["type"], "link");
            let b = bookmark("posted", body["url"].as_str().unwrap());
            list.lock().unwrap().insert(0, b.clone());
            ResponseTemplate::new(201).set_body_json(b)
        })
        .mount(&server)
        .await;
    (server, bookmarks)
}

#[tokio::test]
async fn connecting_checks_the_key_and_never_returns_it() {
    let t = TestApp::new().await;
    let (server, _) = karakeep().await;
    assert_eq!(t.get("/api/karakeep").await["account"], Value::Null);
    assert_eq!(t.connect(&server.uri(), "wrong").await, StatusCode::BAD_REQUEST);
    assert_eq!(t.get("/api/karakeep").await["account"], Value::Null);

    assert_eq!(t.connect(&format!("{}/api/v1/", server.uri()), KEY).await, StatusCode::NO_CONTENT);
    let status = t.get("/api/karakeep").await;
    assert_eq!(status["account"]["url"], server.uri());
    assert!(!status.to_string().contains(KEY));
}

#[tokio::test]
async fn highlights_follow_saves_and_can_be_finished() {
    let t = TestApp::new().await;
    let (server, bookmarks) = karakeep().await;
    let (liked, ignored) = t.library(&bookmarks).await;
    t.connect(&server.uri(), KEY).await;
    t.update().await;

    let status = t.get("/api/karakeep").await;
    assert_eq!((&status["account"]["saves"], &status["account"]["matched"]), (&json!(6), &json!(6)));
    assert_eq!(status["account"]["last_error"], Value::Null);

    let picks = t.highlights().await;
    assert_eq!(picks.len(), 2, "two per feed, none from the feed that is never saved");
    assert!(picks.iter().all(|id| liked.contains(id)), "{picks:?} {liked:?}");
    let top = &t.get("/api/entries?highlights=true").await["entries"][0];
    assert_eq!((&top["feed_engaged"], &top["feed_seen"]), (&json!(6), &json!(8)));
    assert_eq!(t.get("/api/tree").await["highlights"], 2);

    // Reading one leaves its place empty.
    t.call(Method::PATCH, &format!("/api/entries/{}", picks[0]), Some(json!({"is_read": true}))).await;
    t.update().await;
    let mut after = t.highlights().await;
    let mut before = picks.clone();
    after.sort_unstable();
    before.sort_unstable();
    assert_eq!(after, before);
    assert_eq!(t.get("/api/tree").await["highlights"], 1);

    let (_, r) = t.call(Method::POST, "/api/entries/mark-read", Some(json!({"keep_highlights": true}))).await;
    assert_eq!(r["marked"], (liked.len() + ignored.len() - picks.len()) as i64);
    let tree = t.get("/api/tree").await;
    assert_eq!((&tree["unread"], &tree["highlights"]), (&json!(1), &json!(1)));
    let (_, r) = t.call(Method::POST, "/api/entries/mark-read", Some(json!({"highlights": true}))).await;
    assert_eq!(r["marked"], 1);
}

#[tokio::test]
async fn previews_need_a_paid_feed() {
    let t = TestApp::new().await;
    let (server, bookmarks) = karakeep().await;
    let (liked, _) = t.library(&bookmarks).await;
    sqlx::query("UPDATE entries SET is_preview = 1 WHERE id IN (?, ?)")
        .bind(liked[0])
        .bind(liked[1])
        .execute(&t.state.db)
        .await
        .unwrap();
    t.connect(&server.uri(), KEY).await;
    t.update().await;
    assert_eq!(t.highlights().await, [liked[2]]);

    let feed = t.get("/api/entries").await["entries"].as_array().unwrap().iter().find(|e| e["id"] == liked[0]).unwrap()["feed_id"].clone();
    let paid = |on: bool| t.call(Method::PATCH, "/api/feeds/1", Some(json!({"paid": on})));
    assert_eq!(feed, 1);
    paid(true).await;
    t.update().await;
    assert_eq!(t.highlights().await.len(), 2);
    let unread = |v: Value| v["unread"].as_i64().unwrap();
    let before = unread(t.get("/api/tree").await);
    let (_, r) = t.call(Method::POST, "/api/skip-previews", Some(json!({"skip": true}))).await;
    assert_eq!(r["marked"], 0, "paid previews stay unread");

    // Cancelling hides its previews at once.
    paid(false).await;
    assert!(t.highlights().await.iter().all(|id| *id == liked[2]));
    let (_, r) = t.call(Method::POST, "/api/skip-previews", Some(json!({"skip": true}))).await;
    assert_eq!(r["marked"], 2);
    let tree = t.get("/api/tree").await;
    assert_eq!((unread(tree.clone()), &tree["skip_previews"]), (before - 2, &json!(true)));
}

#[tokio::test]
async fn sync_picks_up_new_saves_and_survives_errors() {
    let t = TestApp::new().await;
    let (server, bookmarks) = karakeep().await;
    let (liked, _) = t.library(&bookmarks).await;
    t.connect(&server.uri(), KEY).await;

    // Saving before the first sync must not make it stop early.
    let (status, _) = t.call(Method::POST, &format!("/api/entries/{}/karakeep", liked[0]), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    t.update().await;
    assert_eq!(t.get("/api/karakeep").await["account"]["saves"], 7);
    assert!(!t.highlights().await.contains(&liked[0]), "already saved");

    bookmarks.lock().unwrap().insert(0, bookmark("later", "https://site.example/liked-new-1"));
    t.update().await;
    let entries = t.get("/api/entries?limit=100").await;
    let saved = |id: i64| entries["entries"].as_array().unwrap().iter().any(|e| e["id"] == id && e["is_saved"] == true);
    assert!(saved(liked[0]) && saved(liked[1]) && !saved(liked[2]));

    let picks = t.highlights().await;
    server.reset().await;
    t.update().await;
    assert!(t.get("/api/karakeep").await["account"]["last_error"].is_string());
    assert_eq!(t.highlights().await, picks);
}

#[tokio::test]
async fn retention_keeps_the_counts_and_disconnecting_forgets_the_bookmarks() {
    let t = TestApp::new().await;
    let (server, bookmarks) = karakeep().await;
    t.library(&bookmarks).await;
    t.connect(&server.uri(), KEY).await;
    t.update().await;

    sqlx::query("UPDATE entries SET published_at = 1, last_seen_at = 1 WHERE url LIKE '%liked-old-0%' OR url LIKE '%liked-old-7%'")
        .execute(&t.state.db)
        .await
        .unwrap();
    assert_eq!(feeds::purge_old_entries(&t.state).await.unwrap(), 2);
    t.update().await;
    let top = &t.get("/api/entries?highlights=true").await["entries"][0];
    assert_eq!((&top["feed_engaged"], &top["feed_seen"]), (&json!(6), &json!(8)));

    assert_eq!(t.call(Method::DELETE, "/api/karakeep", None).await.0, StatusCode::NO_CONTENT);
    t.update().await;
    assert_eq!(t.highlights().await, Vec::<i64>::new());
    assert_eq!(t.get("/api/highlights").await["engaged"], 0);
    for table in ["karakeep_accounts", "karakeep_saves"] {
        let sql = sqlx::AssertSqlSafe(format!("SELECT COUNT(*) FROM {table}"));
        let n: i64 = sqlx::query_scalar(sql).fetch_one(&t.state.db).await.unwrap();
        assert_eq!(n, 0, "{table}");
    }
}

#[tokio::test]
async fn stars_teach_the_ranking_until_they_are_removed() {
    let t = TestApp::new().await;
    let (liked, ignored) = t.library(&Bookmarks::default()).await;
    let old: Vec<i64> = sqlx::query_scalar("SELECT id FROM entries WHERE url LIKE '%/liked-old-%' LIMIT 5")
        .fetch_all(&t.state.db)
        .await
        .unwrap();
    let star = async |id: i64, on: bool| t.call(Method::PATCH, &format!("/api/entries/{id}"), Some(json!({"is_starred": on}))).await;
    for id in &old {
        star(*id, true).await;
    }
    // Already kept, so it needs no highlight.
    star(liked[0], true).await;
    t.update().await;
    let seen = t.get("/api/highlights").await;
    assert_eq!((&seen["starred"], &seen["read"], &seen["engaged"]), (&json!(6), &json!(0), &json!(6)));
    let picks = t.highlights().await;
    assert!(picks.contains(&liked[1]) && picks.contains(&liked[2]) && !picks.contains(&liked[0]), "{picks:?}");
    assert!(!picks.iter().any(|id| ignored.contains(id)), "{picks:?}");

    star(old[0], false).await;
    star(liked[0], false).await;
    t.update().await;
    assert_eq!(t.get("/api/highlights").await["engaged"], 4);
}

#[tokio::test]
async fn reading_and_opening_teach_the_ranking_without_karakeep() {
    let t = TestApp::new().await;
    let (read, ignored) = (t.feed("read").await, t.feed("ignored").await);
    let mut old = Vec::new();
    for i in 0..8 {
        old.push(t.entry(read, &format!("read-old-{i}"), 20).await);
        t.entry(ignored, &format!("ignored-old-{i}"), 20).await;
    }
    let new = [t.entry(read, "read-new", 0).await, t.entry(ignored, "ignored-new", 0).await];

    let report = async |id: i64, body: Value| t.call(Method::POST, &format!("/api/entries/{id}/activity"), Some(body)).await;
    for id in &old[..3] {
        assert_eq!(report(*id, json!({"opened": true})).await.0, StatusCode::NO_CONTENT);
    }
    // Time adds up over visits; a glance is not enough.
    for id in &old[3..6] {
        report(*id, json!({"seconds": 10})).await;
        report(*id, json!({"seconds": -100})).await;
    }
    t.update().await;
    let seen = t.get("/api/highlights").await;
    assert_eq!((&seen["opened"], &seen["read"], &seen["engaged"]), (&json!(3), &json!(0), &json!(3)));
    assert_eq!(t.highlights().await, Vec::<i64>::new(), "too little to go on");

    for id in &old[3..6] {
        report(*id, json!({"seconds": 10})).await;
    }
    t.update().await;
    let seen = t.get("/api/highlights").await;
    assert_eq!((&seen["opened"], &seen["read"], &seen["engaged"]), (&json!(3), &json!(3), &json!(6)));
    assert_eq!(t.highlights().await, [new[0]]);
    let top = &t.get("/api/entries?highlights=true").await["entries"][0];
    assert_eq!((&top["feed_engaged"], &top["feed_seen"], &top["is_saved"]), (&json!(6), &json!(8), &json!(false)));

    assert_eq!(report(9999, json!({"opened": true})).await.0, StatusCode::NOT_FOUND);

    // Retention must not turn articles that were read into ones that were passed over.
    sqlx::query("UPDATE entries SET published_at = 1, last_seen_at = 1 WHERE id = ?").bind(old[0]).execute(&t.state.db).await.unwrap();
    assert_eq!(feeds::purge_old_entries(&t.state).await.unwrap(), 1);
    t.update().await;
    let counts = async || {
        let top = t.get("/api/entries?highlights=true").await["entries"][0].clone();
        (top["feed_engaged"].clone(), top["feed_seen"].clone())
    };
    assert_eq!(counts().await, (json!(6), json!(8)));

    // Trying Karakeep and leaving again must not lose any of it.
    let (server, _) = karakeep().await;
    t.connect(&server.uri(), KEY).await;
    t.call(Method::DELETE, "/api/karakeep", None).await;
    t.update().await;
    assert_eq!(counts().await, (json!(6), json!(8)));
}
