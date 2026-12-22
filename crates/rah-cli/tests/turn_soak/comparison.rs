//! Opt-in measurements. A wrong answer is a data point, so run both
//! settings to completion. The separate strict card tests remain unchanged.
use super::*;

// User input, exact answer, and the only allowed file read, if any.
type Case = (&'static str, &'static str, Option<&'static str>);

const CARDS: &[Case] = &[
    ("start cards", "H-319", None),
    ("next", "Willowmere", None),
    ("next", "Foxglove", None),
    ("next", "DONE", None),
];
const NUMBERED: &[Case] = &[
    ("開始卡片", "Iris", None),
    ("請問櫃台的值是什麼？只回答數值。", "Elm", None),
    ("請把櫃台改為Teal。Reply only OK.", "OK", None),
    ("請將櫃台更正為Violet，取消涼亭。Reply only OK.", "OK", None),
    ("請問櫃台的值是什麼？只回答數值。", "Violet", None),
    ("繼續", "Violet", None),
    ("繼續", "Cedar", None),
    ("繼續", "DONE", None),
];
const READS: &[Case] = &[
    (
        "Read alpha.txt, beta.txt and gamma.txt in order, one file per turn. Start now with alpha.txt. Each time I say next, read the next file. Call fs.read exactly once per turn. Return only the code in that file.",
        "K-418",
        Some("alpha.txt"),
    ),
    ("next", "R-82", Some("beta.txt")),
    ("next", "H-319", Some("gamma.txt")),
];
const CONTROL: &[Case] = &[
    (
        "What is the return type of Vec::len in Rust? Reply with the type only.",
        "usize",
        None,
    ),
    (
        "What does [3, 8, 5][1] evaluate to in Rust? Return only the number.",
        "8",
        None,
    ),
    (
        "Convert next_item to camelCase. Return just the identifier.",
        "nextItem",
        None,
    ),
];

#[tokio::test]
#[ignore = "paired live measurements, requires RAH_SMALL_MODEL and RAH_SMALL_MODEL_PORT on loopback"]
async fn live_continuation_comparison() {
    let dir = TempDir::new("continuation-comparison");
    for &(_, answer, file) in READS {
        std::fs::write(
            dir.workspace().join(file.unwrap()),
            format!("Code: {answer}\n"),
        )
        .unwrap();
    }
    for pass in 1..=2 {
        for (name, cases) in [
            ("cards", CARDS),
            ("numbered", NUMBERED),
            ("reads", READS),
            ("control", CONTROL),
        ] {
            for enabled in [pass == 2, pass == 1] {
                let (mut distribution, model) = live_distribution(&dir);
                assert!(distribution.set_config(
                    "context-default",
                    "continuation_hint",
                    json!(enabled)
                ));
                let host = kernel(&distribution).await;
                let handle = host.handle();
                let timing = probe(&host).await;
                let id = match name {
                    "cards" => {
                        seed_workshop(&handle, CORRECTIONS, CARD_INSTRUCTIONS)
                            .await
                            .0
                    }
                    "numbered" => seed_workshop(&handle, &[], &[(26, NUMBERED_PLAN)]).await.0,
                    _ => new_session(&handle).await,
                };
                for (i, &(input, expected, file)) in cases.iter().enumerate() {
                    timing.lock().unwrap().next_turn();
                    let start = Instant::now();
                    let events = checked_turn(&handle, &id, input, Some(&timing)).await;
                    let elapsed = start.elapsed().as_millis();
                    let Some(AgentEvent::Completed { output, .. }) = events.last() else {
                        unreachable!()
                    };
                    let answer = output.message.content.trim();
                    let calls: Vec<_> = events
                        .iter()
                        .filter_map(|event| match event {
                            AgentEvent::ToolRequested { tool_call, .. } => Some(tool_call),
                            _ => None,
                        })
                        .collect();
                    let tools_ok = match (file, calls.as_slice()) {
                        (None, []) => true,
                        (Some(path), [call]) => {
                            call.name.as_str() == "fs.read" && call.input.0["path"] == path
                        }
                        _ => false,
                    };
                    let t = timing.lock().unwrap();
                    let usage: Vec<_> = t.requests.iter().map(|s| s.usage).collect();
                    let strict = answer == expected
                        && tools_ok
                        && usage.len() == 1 + usize::from(file.is_some());
                    eprintln!(
                        "comparison {}",
                        json!({
                            "model":model, "pass":pass, "scenario":name, "hint":enabled, "turn":i+1,
                            "elapsed_ms":elapsed, "assembly_us":t.assembly_us, "first_text_ms":t.first_text_ms,
                            "expected":expected, "answer":answer, "strict":strict, "tools_ok":tools_ok,
                            "calls":calls.len(), "usage":usage,
                        })
                    );
                }
                host.shutdown().await.unwrap();
            }
        }
    }
}
