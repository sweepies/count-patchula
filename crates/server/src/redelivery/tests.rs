use super::*;
use patchula_testkit::github::{FakeGitHub, Matcher};
use serde_json::json;

fn app(github: &Arc<FakeGitHub>) -> Arc<App> {
    static PEM: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    let pem = PEM.get_or_init(|| patchula_testkit::app_key::AppKey::generate().pkcs1_pem());
    App::new(
        1,
        pem.as_bytes(),
        github.clone(),
        &patchula_github::Options {
            api_url: reqwest::Url::parse("https://api.github.com/").unwrap(),
            ..Default::default()
        },
    )
    .unwrap()
}

async fn memory() -> Cache {
    Cache::open(":memory:", Default::default()).await.unwrap()
}

fn transcripts() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/transcripts.tsv")
}

/// The attempt ids GitHub was asked to redeliver, in order.
fn redelivered(github: &FakeGitHub) -> Vec<u64> {
    github
        .requests()
        .into_iter()
        .filter(|(method, _)| method == "POST")
        .map(|(_, path)| {
            path.strip_prefix("/app/hook/deliveries/")
                .and_then(|rest| rest.strip_suffix("/attempts"))
                .unwrap()
                .parse()
                .unwrap()
        })
        .collect()
}

/// How many times the deliveries listing was read.
fn listings(github: &FakeGitHub) -> usize {
    github
        .requests()
        .iter()
        .filter(|(method, path)| method == "GET" && path == "/app/hook/deliveries")
        .count()
}

fn minutes(n: i64) -> chrono::Duration {
    chrono::Duration::minutes(n)
}

#[tokio::test]
async fn a_failed_delivery_is_redelivered_once() {
    let github = Arc::new(FakeGitHub::new("owner/repo"));
    let failed = github.deliver("failed", 503, minutes(30));
    // GitHub accepts the first request but has not made the attempt by the
    // next pass.
    github
        .on(Matcher::Route {
            method: reqwest::Method::POST,
            path: format!("/app/hook/deliveries/{failed}/attempts"),
        })
        .times(1)
        .respond(202, json!({}));
    let mut redelivery = Redelivery::new(app(&github), memory().await);
    assert_eq!(
        redelivery.pass().await.unwrap(),
        Pass {
            read: 1,
            redelivered: 1,
            refused: 0,
            ..Pass::default()
        }
    );
    // Asked already, and no newer attempt: asking again would send it twice.
    assert_eq!(redelivery.pass().await.unwrap().redelivered, 0);
    // The redelivery is made and succeeds.
    {
        let mut state = github.state();
        let mut attempt = state.deliveries[0].clone();
        attempt.id = 2;
        attempt.redelivery = true;
        attempt.status_code = 202;
        state.deliveries.push(attempt);
    }
    assert_eq!(redelivery.pass().await.unwrap().redelivered, 0);
    assert_eq!(redelivered(&github), vec![failed]);
    patchula_testkit::transcripts::check(&transcripts());
}

#[tokio::test]
async fn a_delivery_with_any_successful_attempt_is_not_redelivered() {
    let github = Arc::new(FakeGitHub::new("owner/repo"));
    github.deliver("ok", 202, minutes(40));
    github.deliver("recovered", 503, minutes(30));
    github.deliver("recovered", 200, minutes(20));
    github.deliver("recovered", 0, minutes(10));
    let mut redelivery = Redelivery::new(app(&github), memory().await);
    assert_eq!(
        redelivery.pass().await.unwrap(),
        Pass {
            read: 4,
            redelivered: 0,
            refused: 0,
            ..Pass::default()
        }
    );
    assert!(redelivered(&github).is_empty());
    patchula_testkit::transcripts::check(&transcripts());
}

#[tokio::test]
async fn a_failed_redelivery_is_retried_on_the_next_pass() {
    let github = Arc::new(FakeGitHub::new("owner/repo"));
    let failed = github.deliver("failed", 503, minutes(30));
    github.state().redelivery_statuses.push_back(502);
    let mut redelivery = Redelivery::new(app(&github), memory().await);
    assert_eq!(redelivery.pass().await.unwrap().redelivered, 1);
    // The redelivery answered 502: ask again, naming that newest attempt.
    assert_eq!(redelivery.pass().await.unwrap().redelivered, 1);
    // The second redelivery succeeded.
    assert_eq!(redelivery.pass().await.unwrap().redelivered, 0);
    assert_eq!(redelivered(&github), vec![failed, failed + 1]);
    patchula_testkit::transcripts::check(&transcripts());
}

#[tokio::test]
async fn a_refused_redelivery_request_is_asked_again_and_holds_the_cursor() {
    let github = Arc::new(FakeGitHub::new("owner/repo"));
    let failed = github.deliver("failed", 503, minutes(60));
    github.deliver("later", 200, minutes(10));
    github
        .on(Matcher::Route {
            method: reqwest::Method::POST,
            path: format!("/app/hook/deliveries/{failed}/attempts"),
        })
        .times(1)
        .respond(500, json!({"message":"Server Error"}));
    let cache = memory().await;
    let mut redelivery = Redelivery::new(app(&github), cache.clone());
    assert_eq!(
        redelivery.pass().await.unwrap(),
        Pass {
            read: 2,
            redelivered: 0,
            refused: 1,
            ..Pass::default()
        }
    );
    let held = github.state().deliveries[0].delivered_at.timestamp();
    let cursor = cache
        .state::<Cursor>(&CursorScope { app: 1 })
        .await
        .unwrap();
    assert_eq!(cursor, Some(Cursor { delivered_at: held }));
    assert_eq!(redelivery.pass().await.unwrap().redelivered, 1);
    assert_eq!(redelivered(&github), vec![failed, failed]);
    patchula_testkit::transcripts::check(&transcripts());
}

#[tokio::test]
async fn the_cursor_advances_and_survives_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let github = Arc::new(FakeGitHub::new("owner/repo"));
    // Three days of deliveries, more than one page: the oldest failed.
    let old = github.deliver("old-failure", 503, minutes(72 * 60));
    for i in 1..150 {
        github.deliver(&format!("delivery-{i}"), 202, minutes(72 * 60 - i * 10));
    }
    let newest = github
        .state()
        .deliveries
        .last()
        .unwrap()
        .delivered_at
        .timestamp();
    {
        let cache = Cache::open_dir(dir.path(), Default::default())
            .await
            .unwrap();
        let mut redelivery = Redelivery::new(app(&github), cache.clone());
        // The first start reads everything GitHub keeps.
        assert_eq!(
            redelivery.pass().await.unwrap(),
            Pass {
                read: 150,
                redelivered: 1,
                refused: 0,
                ..Pass::default()
            }
        );
        assert_eq!(listings(&github), 2);
        let cursor = cache
            .state::<Cursor>(&CursorScope { app: 1 })
            .await
            .unwrap();
        assert_eq!(
            cursor,
            Some(Cursor {
                delivered_at: newest
            })
        );
    }
    let after = github.deliver("after-restart", 503, minutes(1));
    let cache = Cache::open_dir(dir.path(), Default::default())
        .await
        .unwrap();
    let mut redelivery = Redelivery::new(app(&github), cache.clone());
    // One page reaches the cursor: the newest old delivery inside the
    // overlap, the old failure's successful redelivery and the new failure.
    assert_eq!(
        redelivery.pass().await.unwrap(),
        Pass {
            read: 3,
            redelivered: 1,
            refused: 0,
            ..Pass::default()
        }
    );
    assert_eq!(listings(&github), 3);
    assert_eq!(redelivered(&github), vec![old, after]);
    let cursor = cache
        .state::<Cursor>(&CursorScope { app: 1 })
        .await
        .unwrap()
        .unwrap();
    assert!(cursor.delivered_at > newest);
    patchula_testkit::transcripts::check(&transcripts());
}

#[tokio::test]
async fn a_refused_delivery_is_not_redelivered() {
    let github = Arc::new(FakeGitHub::new("owner/repo"));
    github.deliver("bad-signature", 401, minutes(50));
    github.deliver("too-big", 413, minutes(40));
    let unanswered = github.deliver("unanswered", 0, minutes(30));
    // Refused once, then a redelivery got no answer: worth another try.
    github.deliver("flaky", 400, minutes(20));
    let flaky = github.deliver("flaky", 0, minutes(10));
    let mut redelivery = Redelivery::new(app(&github), memory().await);
    assert_eq!(
        redelivery.pass().await.unwrap(),
        Pass {
            read: 5,
            redelivered: 2,
            refused: 0,
            ..Pass::default()
        }
    );
    let mut asked = redelivered(&github);
    asked.sort();
    assert_eq!(asked, vec![unanswered, flaky]);
    patchula_testkit::transcripts::check(&transcripts());
}

#[tokio::test]
async fn a_first_scan_past_the_page_cap_keeps_what_it_read() {
    let github = Arc::new(FakeGitHub::new("owner/repo"));
    // Older than two pages reach: left to the sweep.
    github.deliver("old-failure", 503, minutes(72 * 60));
    for i in 1..250 {
        github.deliver(&format!("delivery-{i}"), 202, minutes(72 * 60 - i * 10));
    }
    let recent = github.deliver("recent-failure", 503, minutes(1));
    let newest = github
        .state()
        .deliveries
        .last()
        .unwrap()
        .delivered_at
        .timestamp();
    let cache = memory().await;
    let mut redelivery = Redelivery::new(app(&github), cache.clone());
    redelivery.pages = 2;
    assert_eq!(
        redelivery.pass().await.unwrap(),
        Pass {
            read: 200,
            redelivered: 1,
            refused: 0,
            truncated: true,
            limited: false,
        }
    );
    assert_eq!(listings(&github), 2);
    assert_eq!(redelivered(&github), vec![recent]);
    let cursor = cache
        .state::<Cursor>(&CursorScope { app: 1 })
        .await
        .unwrap();
    assert_eq!(
        cursor,
        Some(Cursor {
            delivered_at: newest
        })
    );
    patchula_testkit::transcripts::check(&transcripts());
}

#[tokio::test]
async fn a_failed_delivery_behind_a_proxy_timeout_or_limit_is_redelivered() {
    let github = Arc::new(FakeGitHub::new("owner/repo"));
    let timeout = github.deliver("proxy-timeout", 408, minutes(30));
    let limited = github.deliver("proxy-limit", 429, minutes(20));
    let mut redelivery = Redelivery::new(app(&github), memory().await);
    assert_eq!(redelivery.pass().await.unwrap().redelivered, 2);
    let mut asked = redelivered(&github);
    asked.sort();
    assert_eq!(asked, vec![timeout, limited]);
    patchula_testkit::transcripts::check(&transcripts());
}

#[tokio::test(start_paused = true)]
async fn a_rate_limited_refusal_ends_the_pass_and_the_next_resumes() {
    let github = Arc::new(FakeGitHub::new("owner/repo"));
    let a = github.deliver("a", 503, minutes(10));
    let b = github.deliver("b", 503, minutes(30));
    let c = github.deliver("c", 503, minutes(20));
    github.deliver("later", 200, minutes(1));
    let route = Matcher::Route {
        method: reqwest::Method::POST,
        path: format!("/app/hook/deliveries/{a}/attempts"),
    };
    // GitHub refuses the first request of each of three passes, in turn:
    // "the endpoint has been spammed", a secondary rate limit, and a 429.
    github
        .on(route.clone())
        .times(1)
        .respond(422, json!({"message":"Validation Failed"}));
    github.on(route.clone()).times(1).respond(
        403,
        json!({"message":"You have exceeded a secondary rate limit"}),
    );
    github
        .on(route)
        .times(1)
        .respond(429, json!({"message":"Too Many Requests"}));
    let cache = memory().await;
    let mut redelivery = Redelivery::new(app(&github), cache.clone());
    let oldest = github.state().deliveries[1].delivered_at.timestamp();
    for _ in 0..3 {
        // The pass stops at the refusal: "b" and "c" go unasked, and the
        // cursor holds at the oldest of them.
        assert_eq!(
            redelivery.pass().await.unwrap(),
            Pass {
                read: 4,
                redelivered: 0,
                refused: 1,
                truncated: false,
                limited: true,
            }
        );
        let cursor = cache
            .state::<Cursor>(&CursorScope { app: 1 })
            .await
            .unwrap();
        assert_eq!(
            cursor,
            Some(Cursor {
                delivered_at: oldest
            })
        );
    }
    // The next pass, paced after the rate limit, asks for all three.
    assert_eq!(redelivery.pass().await.unwrap().redelivered, 3);
    assert_eq!(redelivered(&github), vec![a, a, a, a, b, c]);
    patchula_testkit::transcripts::check(&transcripts());
}
