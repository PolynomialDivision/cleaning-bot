//! 👀 on a resident's `!plan pdf` and on her photo of a paper plan while the bot works on it
//! (`mxbot_common::working`).

use super::*;

/// What the bot sent about `target`: its reactions to it and their redactions, in order.
fn about(sent: &[Sent], target: &str) -> Vec<String> {
    let reactions: Vec<String> = sent
        .iter()
        .enumerate()
        .filter(|(_, s)| s.event_type == "m.reaction" && s.relates_to() == Some(target))
        .map(|(n, _)| format!("$sent-{}", n + 1))
        .collect();
    sent.iter()
        .filter_map(|s| match s.event_type.as_str() {
            "m.reaction" if s.relates_to() == Some(target) => {
                Some(format!("react {}", s.key().unwrap_or_default()))
            }
            "m.room.redaction" if reactions.iter().any(|r| s.redacts() == Some(r)) => {
                Some("redact".to_owned())
            }
            _ => None,
        })
        .collect()
}

/// Wait (at most a minute: the paper worker runs) until `done`, then until the server is quiet.
async fn until(b: &Bench, done: impl AsyncFn(&Bench) -> bool) {
    for _ in 0..600 {
        if done(b).await {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    b.server.settle().await;
}

/// Her `!plan pdf` is done (answered or not).
async fn pdf_done(b: &Bench) -> bool {
    b.state().await.processed_commands.contains("$pdf:0")
}

#[tokio::test]
async fn switched_off_a_pdf_and_a_paper_photo_get_no_mark() {
    let b = cleaning_bot().await;
    b.sent().await;
    b.deliver(HOUSE, vec![text("$pdf", ALICE, "!plan pdf")])
        .await;
    until(&b, pdf_done).await;
    b.deliver(HOUSE, vec![image("$photo", ALICE)]).await;
    until(&b, async |b: &Bench| b.downloads().await > 0).await;
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    let sent = b.server.sent().await;
    assert!(
        about(&sent, "$pdf").is_empty(),
        "{:?}",
        sent.iter().map(describe).collect::<Vec<_>>()
    );
    assert!(about(&sent, "$photo").is_empty());
}

#[tokio::test]
async fn a_pdf_and_a_paper_photo_show_eyes_while_the_bot_works_and_lose_them_after() {
    let b = cleaning_bot_working(std::time::Duration::ZERO).await;
    b.server.serves_reactions_it_made().await;
    b.sent().await;
    let (client, inbound) = (&b.bot.client, &b.inbound);
    let pdf = vec![text("$pdf", ALICE, "!plan pdf")];
    b.server.deliver(client, inbound, room(HOUSE), pdf).await;
    let redacted = async |b: &Bench, target: &str| about(&b.server.sent().await, target).len() > 1;
    until(&b, async |b: &Bench| redacted(b, "$pdf").await).await;
    // a photo takes a while to load
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path_regex("/download/"))
        .respond_with(
            wiremock::ResponseTemplate::new(200)
                .set_body_bytes(b"not a picture".to_vec())
                .set_delay(std::time::Duration::from_millis(500)),
        )
        .with_priority(1)
        .mount(b.server.server().server())
        .await;
    let photo = vec![image("$photo", ALICE)];
    b.server.deliver(client, inbound, room(HOUSE), photo).await;
    until(&b, async |b: &Bench| redacted(b, "$photo").await).await;

    let sent = b.server.sent().await;
    assert_eq!(about(&sent, "$pdf"), ["react 👀", "redact"]);
    assert_eq!(about(&sent, "$photo"), ["react 👀", "redact"]);
    assert!(b.state().await.processed_commands.contains("$pdf:0"));
}

#[tokio::test]
async fn a_quick_answer_shows_no_eyes() {
    let b = cleaning_bot_working(std::time::Duration::from_secs(60)).await;
    b.server.serves_reactions_it_made().await;
    let pdf = vec![text("$pdf", ALICE, "!plan pdf")];
    b.server
        .deliver(&b.bot.client, &b.inbound, room(HOUSE), pdf)
        .await;
    until(&b, pdf_done).await;
    assert!(about(&b.server.sent().await, "$pdf").is_empty());
}
