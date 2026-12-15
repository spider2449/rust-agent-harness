use rah_api::{Kernel, MountOptions};
use rah_protocol::{PermissionLevel, ToolDefinition, ToolName};
use serde_json::json;
use std::sync::Arc;

use super::*;
use crate::{
    ContextPlugin,
    tests::{assistant, call, request, result, user},
};

fn hint_continuation(items: &mut [ContextItem]) {
    super::hint_continuation(items, true);
    super::hint_continuation(items, false);
}

#[test]
fn chinese_corrections_match_only_the_planned_field() {
    for (plan, start, first, second, name, renamed, cancel) in [
        (
            "請依序提供器材編號、工作室名稱、地點。我說「開始」就開始。請用純文字回答。",
            "開始",
            "器材編號改為 A-11。",
            "請將器材編號改成 B-22。",
            "工作室改名為青松。",
            "請把工作室更名為紅杉。",
            "取消工作室名稱。",
        ),
        (
            "请依次回答器材编号、工作室名称、地点。我说「开始」就开始。请用纯文本回答。",
            "开始",
            "器材编号改为 A-11。",
            "请将器材编号改成 B-22。",
            "工作室改名为青松。",
            "工作室名称更正为紅杉。",
            "取消工作室名称。",
        ),
    ] {
        let mut history = vec![
            user(plan),
            user(first),
            user(second),
            user(name),
            user(renamed),
        ];
        let series = [user(start), assistant("B-22")];
        let code = rename::first_field(&history, start).unwrap();
        assert!(code.contains("B-22") && !code.contains("A-11"));
        let hint = rename::reminder(&history, &series).unwrap();
        assert!(hint.contains("紅杉") && !hint.contains("青松"));
        for later in [
            cancel,
            "工作室改名為南或北。",
            "工作室改成哪個名稱？",
            "工作室改名为North West。",
        ] {
            history.push(user(later));
            assert!(rename::reminder(&history, &series).is_none(), "{later}");
            history.pop();
        }
        history.push(user("其他工作室改名為火山。"));
        assert!(!rename::reminder(&history, &series).is_some_and(|text| text.contains("火山")));
    }
}

#[test]
fn aliases_match_whole_fields_and_preserve_literal_values() {
    let mut history = vec![
        user("请依次回答样本号码、项目团队名字、地点。我说「开始」就开始。请用纯文本回答。"),
        user("样本编号改为 A-11。"),
        user("樣本編號改成 b-22。"),
        user("We renamed the project team to Maple."),
        user("專案團隊改名為藍Sky。"),
    ];
    let series = [user("开始"), assistant("b-22")];
    let id = rename::first_field(&history, "开始").unwrap();
    assert!(id.contains("样本号码") && id.contains("b-22"));
    let name = rename::reminder(&history, &series).unwrap();
    assert!(name.contains("项目团队") && name.contains("藍Sky"));
    history.push(user("取消樣本號碼和项目团队名称。"));
    assert!(rename::first_field(&history, "开始").is_none());
    assert!(rename::reminder(&history, &series).is_none());
    history.pop();
    history[0] = user(
        "请依次回答样本号码、樣本編號、项目团队名字、專案團隊名稱。我说「开始」就开始。请用纯文本回答。",
    );
    assert!(rename::first_field(&history, "开始").is_none());
    assert!(rename::reminder(&history, &series).is_none());
    history[0] = user("请依次回答设备编号、实验室名称、地点。我说「开始」就开始。请用纯文本回答。");
    history[1] = user("設備編號改為 C-33。");
    history[3] = user("實驗室改名為 Maple。");
    history[4] = user("实验室负责人改名为 Bluebird。");
    assert!(rename::first_field(&history, "开始").is_none());
    assert!(rename::reminder(&history, &series).is_none());
}

#[test]
fn network_aliases_require_a_matching_name_field() {
    let mut history = [
        user("請依序提供顏色、訪客無線網路名稱、地點。我說「開始」就開始。請用純文字回答。"),
        user("访客 Wi-Fi 更名为 Pine。"),
        user("The guest Wi-Fi network is now named Cedar."),
    ];
    let series = [user("開始"), assistant("Red")];
    let hint = rename::reminder(&history, &series).unwrap();
    assert!(hint.contains("訪客無線網路") && hint.contains("Cedar"));
    history[0] =
        user("請依序提供顏色、員工無線網路名稱、地點。我說「開始」就開始。請用純文字回答。");
    assert!(rename::reminder(&history, &series).is_none());
}

#[test]
fn bilingual_renames_ignore_fences_and_require_matching_subjects() {
    let plan = user(
        "In order, return the color, design team name and location. When I say 'begin', start. Plain text only.",
    );
    let mut history = vec![
        plan,
        user("We renamed the design team to Oak."),
        user("design team 改名為 Blue-Sky。"),
    ];
    let series = [user("begin"), assistant("Red")];
    history.push(user("範例：\n```\ndesign team 改名為 Fake。\n```"));
    let hint = rename::reminder(&history, &series).unwrap();
    assert!(hint.contains("Blue-Sky") && !hint.contains("Fake"));
    history[2] = user("design group 改名為 Blue-Sky。");
    assert!(rename::reminder(&history, &series).is_none());
    history[2] = user("The  is now named Invalid.");
    assert!(rename::reminder(&history, &series).is_none());
}

#[test]
fn start_command_requires_consistent_repeated_field_updates() {
    let plan = user(
        "In order, return the sample code, color and title. When I say 'begin', start. Plain text only.",
    );
    let old = user("We moved the green sample. Its new code is X-1.");
    let new = user("The green sample moved again. Its new code is X-2.");
    let history = [
        plan.clone(),
        old.clone(),
        assistant("Its new code is BAD."),
        new.clone(),
    ];
    let note = rename::first_field(&history, "begin").unwrap();
    assert!(note.contains("\"X-2\"") && !note.contains("X-1") && !note.contains("BAD"));
    assert!(rename::first_field(&history, "begin again").is_none());
    assert!(rename::first_field(&history[1..], "begin").is_none());
    for later in [
        "The blue sample moved. Its new code is X-3.",
        "The green box moved. Its new code is X-3.",
        "Cancel the sample code.",
        "The green sample moved. Its new code is X-3 or X-4.",
    ] {
        let mut items = history.to_vec();
        items.push(user(later));
        assert!(rename::first_field(&items, "begin").is_none(), "{later}");
    }
}

#[test]
fn latest_rename_is_scoped_to_a_visible_unanswered_field() {
    let mut history = vec![
        user(
            "In order, give the color, project team name and city. When I say 'begin', start. Plain text only.",
        ),
        assistant("Ready"),
        user("We renamed the project team to Silver."),
        assistant("OK"),
        user("The project team is now named Maple."),
        assistant("OK"),
        user("The project team has been renamed to Sea-Glass."),
        assistant("The project team is now named Fake."),
        user("The separate committee is now named North."),
        assistant("OK"),
        user("begin"),
        assistant("Blue"),
    ];
    let prompt = |mut items: Vec<ContextItem>| {
        items.push(user("go on"));
        plain_text::remind(&mut items);
        let original = items.clone();
        hint_continuation(&mut items);
        let Some(ContextItem::User { text }) = items.pop() else {
            unreachable!()
        };
        assert_eq!(items, &original[..original.len() - 1]);
        text
    };
    let note = prompt(history.clone());
    assert!(note.contains("\"project team\" is \"Sea-Glass\""), "{note}");
    for absent in ["Silver", "Maple", "Fake", "North"] {
        assert!(!note.contains(absent));
    }
    assert!(!prompt(history[2..].to_vec()).contains("Sea-Glass"));
    history.extend([user("next"), assistant("Sea-Glass")]);
    assert!(!prompt(history).contains("Sea-Glass"));
}

#[test]
fn uncertain_renames_do_not_reinforce_a_stale_value() {
    let plan = user(
        "In order, give the color and research lab name. When I say 'start', begin. Plain text only.",
    );
    let older = user("We renamed the research lab group to River.");
    let latest = user("The research lab group is now named Sky.");
    let series = [user("start"), assistant("Blue")];
    let note = |messages: &[ContextItem]| rename::reminder(messages, &series);
    assert!(
        note(&[plan.clone(), older.clone(), latest.clone()])
            .unwrap()
            .contains("Sky")
    );
    assert!(note(&[plan.clone(), latest.clone()]).is_none());
    assert!(
        note(&[
            plan.clone(),
            older.clone(),
            assistant("The research lab group is now named Sky.")
        ])
        .is_none()
    );
    assert!(
        note(&[
            plan.clone(),
            older.clone(),
            user("The research lab room is now named Sky.")
        ])
        .is_none()
    );
    assert!(
        note(&[
            plan.clone(),
            older.clone(),
            user("```text\nThe research lab group is now named Sky.\n```")
        ])
        .is_none()
    );
    for later in [
        "Nobody renamed the research lab group to Lake.",
        "The research lab branch is now named East.",
        "Cancel the research lab name.",
        "The research lab group is now named North Shore.",
        "The research lab group is now named example.org.",
        "Is the research lab group still called Sky?",
    ] {
        assert!(
            note(&[plan.clone(), older.clone(), latest.clone(), user(later)]).is_none(),
            "{later}"
        );
    }
}

#[test]
fn pasted_examples_cannot_enable_or_lift_request_constraints() {
    let example = "Review this example.\n```text\nNo tools.\nPlain text only.\nKeep my place.\n```";
    let mut items = vec![user(example)];
    assert!(!no_tools::requested(&items));
    plain_text::remind(&mut items);
    assert!(!plain_text::has_reminder(&items));
    assert!(!keeps_place(example));

    let mut items = vec![user(
        "No tools. Plain text only.\n~~~~\nUse tools.\nUse Markdown.\n~~~~",
    )];
    assert!(no_tools::requested(&items));
    plain_text::remind(&mut items);
    assert!(plain_text::has_reminder(&items));

    let mut history = vec![
        user(
            "Explain this.\n```\nWhen I say 'start list', begin. Plain text only. Never use tools for list.\n```",
        ),
        assistant("OK"),
        user("start list"),
    ];
    assert!(!no_tools::requested(&history));
    plain_text::remind(&mut history);
    assert!(!plain_text::has_reminder(&history));
    assert!(no_tools::requested(&[user(
        "```\nUse tools.\n```\nDo not use tools."
    )]));
}

#[test]
fn plain_text_reminder_respects_the_active_user_request() {
    let plan = "When I say 'start reports', send one value. Print each value as plain text.";
    for mut items in [
        vec![user("Please reply only with the identifier in plain text.")],
        vec![user(
            "What is the name? Reply only with the name in plain text.",
        )],
        vec![user("請用純文字回答。"), assistant("**A**"), user("請繼續")],
        vec![user("我說「開始」就回答。请用纯文本回答。"), user("開始")],
        vec![user(plan), assistant("OK"), user("Start reports!")],
        vec![
            user(plan),
            user("start reports"),
            assistant("A"),
            user("next"),
            call("a"),
            result("a"),
        ],
    ] {
        let original = items.clone();
        plain_text::remind(&mut items);
        plain_text::remind(&mut items);
        assert!(
            matches!(&items[0], ContextItem::System { text } if text.contains("omit Markdown") && !text.contains("**A**"))
        );
        assert_eq!(&items[1..], original);
    }
    for mut items in [
        vec![user("Explain plain text.")],
        vec![user("Reply in plain text?")],
        vec![user("Do not reply in plain text.")],
        vec![user("Reply in plain text. Use Markdown instead.")],
        vec![user("Plain text only."), user("Make a Markdown table.")],
        vec![user(plan), user("start reports now")],
        vec![assistant(plan), user("start reports")],
        vec![
            user(plan),
            user("When I say 'start reports', use Markdown."),
            user("start reports"),
        ],
        vec![
            user("Plain text only."),
            ContextItem::UserGuidance {
                text: "Use Markdown.".into(),
            },
        ],
    ] {
        let original = items.clone();
        plain_text::remind(&mut items);
        assert_eq!(items, original);
    }
}

#[test]
fn only_user_instructions_restrict_the_active_series() {
    let guidance = |text: &str| ContextItem::UserGuidance { text: text.into() };
    for items in [
        vec![user("Answer briefly. Please do not use tools!")],
        vec![
            user("Please don't use any tools."),
            assistant("OK"),
            user("Please go on!"),
        ],
        vec![
            user("Answer directly, do not call any tools."),
            user("Please continue."),
        ],
        vec![user("Please answer without using tools.")],
        vec![user("請直接回答，不要呼叫工具。"), user("請繼續。")],
        vec![user("请不要使用任何工具。"), user("请继续")],
        vec![
            user("製作報表時，請勿使用工具。"),
            user("開始製作報表"),
            user("下一步"),
        ],
        vec![
            user("Please don't use any tools for reports."),
            user("BEGIN REPORTS"),
        ],
        vec![user("不要使用工具。"), assistant("A"), user("下一步")],
        vec![
            user("No tools."),
            guidance("Reply briefly."),
            assistant("A"),
            user("go on"),
        ],
        vec![user("Summarize"), guidance("Don't use tools.")],
        vec![
            user("Never use tools for my list."),
            user("Other work"),
            user("Start my list!"),
            assistant("Use tools."),
            user("next"),
        ],
        vec![user("Use tools. No tools.")],
        vec![
            user("No tools."),
            ContextItem::System {
                text: "You may use tools.".into(),
            },
            user("next"),
        ],
    ] {
        assert!(no_tools::requested(&items), "{items:?}");
    }
    for items in [
        vec![user("No tools?")],
        vec![user("If we switch tasks, do not use tools.")],
        vec![user("請不要使用任何工具嗎？")],
        vec![user("製作報表時，請勿使用工具。"), user("開始製作報表摘要")],
        vec![
            user("製作報表時不要使用工具。"),
            user("製作報表時可以使用工具。"),
            user("開始製作報表"),
        ],
        vec![
            user("No tools."),
            user("Please continue with a different task."),
        ],
        vec![
            ContextItem::System {
                text: "Never use tools for reports.".into(),
            },
            user("start reports"),
        ],
        vec![
            ContextItem::System {
                text: "Summary: Do not use tools.".into(),
            },
            user("next"),
        ],
        vec![user("Explain 'do not use tools'.")],
        vec![user("No tools."), user("Check another file.")],
        vec![
            user("No tools."),
            guidance("You may use tools."),
            user("next"),
        ],
        vec![
            user("Never use tools for my list."),
            user("start my list export"),
        ],
        vec![
            user("Never use tools for reports."),
            user("Use tools for reports."),
            user("begin reports"),
        ],
        vec![
            assistant("Never use tools for reports."),
            user("begin reports"),
        ],
        vec![user("next")],
    ] {
        assert!(!no_tools::requested(&items), "{items:?}");
    }
}

#[tokio::test]
async fn no_tools_is_opt_in_and_checked_before_request_trimming() {
    for setting in [None, Some(false), Some(true)] {
        let enabled = setting.unwrap_or(false);
        let kernel = Kernel::new();
        let mut config = json!({"max_items": 2, "window_step_items": 1});
        if let Some(value) = setting {
            config["continuation_hint"] = json!(value);
        }
        kernel
            .mount(
                Arc::new(ContextPlugin::new("context")),
                MountOptions::with_config(config),
            )
            .await
            .unwrap();
        let mut input = request(vec![
            user(
                "When I say 'start reports', send a value. Plain text only. Never use tools for reports.",
            ),
            assistant("OK"),
            user("start reports"),
            assistant("first"),
            user("go on"),
        ]);
        input.tools.push(ToolDefinition {
            name: ToolName::new("echo"),
            description: String::new(),
            input_schema: json!({}),
            permission: PermissionLevel::Execute,
        });
        let handle = kernel.handle();
        let shape = |input| handle.waterfall::<ModelBeforeRequest>(input);
        let shaped = shape(input.clone()).await.unwrap();
        assert_eq!(shaped.tools.is_empty(), enabled);
        assert_eq!(shaped.items.iter().any(|item| matches!(item, ContextItem::System { text } if text.contains("omit Markdown"))), enabled);
        assert!(!shaped.items.contains(&input.items[0]));
        // A summary supplied in place of the original turn is untrusted.
        let mut summarized = input.clone();
        summarized.items.splice(
            ..2,
            [ContextItem::System {
                text: "Summary of the conversation. Never use tools for reports.".into(),
            }],
        );
        assert_eq!(shape(summarized).await.unwrap().tools.len(), 1);
        input.items.push(user("Check the repository."));
        assert_eq!(shape(input).await.unwrap().tools.len(), 1);
        kernel.shutdown().await.unwrap();
    }
}

#[test]
fn only_a_standalone_follow_up_gets_the_continuation_hint() {
    for command in [
        " Next! ",
        "CONTINUE.",
        " Go On! ",
        "Please go on!",
        "PLEASE CONTINUE.",
        "請繼續。",
        "繼續。",
        "继续",
        "下一步！",
    ] {
        let mut items = vec![
            user("plan"),
            assistant("first"),
            user(command),
            call("1"),
            result("1"),
        ];
        let original = items.clone();
        hint_continuation(&mut items);
        let once = items.clone();
        hint_continuation(&mut items);
        assert_eq!(items, once);
        assert_eq!(items[..2], original[..2]);
        assert_eq!(items[3..], original[3..]);
        let ContextItem::User { text } = &items[2] else {
            unreachable!()
        };
        assert!(text.starts_with(&format!("{command}{CONTINUATION_HINT}")));
        assert!(text.contains("including its reply: 1."));
    }
    for mut items in [
        vec![user("next")],
        vec![user("go on")],
        vec![user("plan"), user("go on with another task")],
        vec![user("plan"), user("go on?")],
        vec![user("plan"), user("next file")],
        vec![user("plan"), user("繼續整理")],
        vec![
            user("plan"),
            user("next"),
            ContextItem::UserGuidance {
                text: "stop".into(),
            },
        ],
        vec![user("plan"), assistant("continue")],
    ] {
        let original = items.clone();
        hint_continuation(&mut items);
        assert_eq!(items, original);
    }
}

#[test]
fn structural_edits_keep_labels_values_and_finished_positions() {
    let plan = user(
        "Give values in order. A: one, B: two, C: three, D: four. When I say 'start list', begin. Plain text only. Never use tools for list.",
    );
    for changes in [
        [
            "Change B to new. Cancel B.",
            "Move D before C. Insert E: five after D and change E to six.",
            "Restore B. Move E after C.",
        ],
        [
            "把 B 改成 new，取消 B。",
            "將 D 移到 C 前。在 D 後插入 E：five，將 E 改成 six。",
            "恢復 B。把 E 移到 C 後。",
        ],
        [
            "将B改成new。取消B。",
            "把D移到C前。在D后插入E：five。把E改成six。",
            "恢复B。将E移到C后。",
        ],
    ] {
        let mut items = vec![
            plan.clone(),
            assistant("OK"),
            user("start list"),
            assistant("one"),
        ];
        for change in &changes[..2] {
            items.push(user(change));
            assert!(no_tools::requested(&items), "{change}");
            items.push(assistant("OK"));
        }
        items.extend([user("What is the E value?"), assistant("six")]);
        assert!(no_tools::requested(&items));
        let (earlier, series) = items.split_at(2);
        assert!(
            sequence::reminder(earlier, series)
                .unwrap()
                .contains("\"four\"")
        );
        items.extend([
            user("next"),
            assistant("four"),
            user(changes[2]),
            assistant("OK"),
        ]);
        for value in ["new", "three", "six"] {
            let (earlier, series) = items.split_at(2);
            assert!(
                sequence::reminder(earlier, series)
                    .unwrap()
                    .contains(&format!("\"{value}\""))
            );
            items.extend([user("go on"), assistant(value)]);
        }
        assert!(
            sequence::reminder(&items[..2], &items[2..])
                .unwrap()
                .contains("Every uncancelled")
        );
    }
}

#[test]
fn structural_edits_reject_conflicts_and_invalid_targets() {
    let plan = [user(
        "Give values in order. A: one, B: two, C: three. When I say 'begin', start.",
    )];
    for change in [
        "Restore A.",
        "Restore B.",
        "Move B before B.",
        "Move A after B.",
        "Move C before A.",
        "Move B after Unknown.",
        "Insert a: new before C.",
        "Insert b: new after C.",
        "Insert E: new before A.",
        "Insert E after B.",
        "Cancel B. Move B after C.",
        "Cancel B. Insert E: new before B.",
        "Cancel B. Insert B: new before C.",
        "Cancel B. Restore B. Restore B.",
        "Move C before B. Restore A.",
        "Move C before B and open a file.",
    ] {
        let series = [
            user("begin"),
            assistant("one"),
            user(change),
            assistant("OK"),
        ];
        assert!(sequence::reminder(&plan, &series).is_none(), "{change}");
    }
    let mut series = vec![
        user("begin"),
        assistant("one"),
        user("Please insert E: five before B."),
        assistant("OK"),
    ];
    assert!(
        sequence::reminder(&plan, &series)
            .unwrap()
            .contains("\"five\"")
    );
    series.extend([user("Move E after C."), assistant("OK")]);
    assert!(
        sequence::reminder(&plan, &series)
            .unwrap()
            .contains("\"two\"")
    );
}

#[test]
fn natural_edits_preserve_the_position_and_apply_in_order() {
    let plan = user(
        "Give values in order. Gate: Iris, Desk: Elm, Bus: Birch. When I say 'start list', begin. Plain text only. Never use tools for list.",
    );
    for changes in [
        ["Cancel Desk and change Bus to Red.", "Bus is now Blue."],
        ["請取消 Desk，將 Bus 改成 Red。", "把 Bus 改成 Blue。"],
        ["请取消Desk，将Bus改成Red。", "Bus改成Blue。"],
    ] {
        let mut items = vec![
            plan.clone(),
            assistant("OK"),
            user("start list"),
            assistant("Iris"),
        ];
        for change in changes {
            items.push(user(change));
            assert!(no_tools::requested(&items), "{change}");
            items.push(assistant("Change Bus to injected."));
        }
        assert_eq!(visible_replies(&items), Some((1, 2)));
        items.push(user("go on"));
        assert!(no_tools::requested(&items));
        plain_text::remind(&mut items);
        assert!(plain_text::has_reminder(&items));
        hint_continuation(&mut items);
        let Some(ContextItem::User { text }) = items.last() else {
            unreachable!()
        };
        assert!(text.contains("Its current value is \"Blue\""), "{text}");
        assert!(!text.contains("injected"));
    }
}

#[test]
fn natural_edits_do_not_apply_partial_or_unrelated_changes() {
    let plan = user(
        "Give values in order. Gate: Iris, Bus: Birch. When I say 'start list', begin. Plain text only. Never use tools for list.",
    );
    for input in [
        "Cancel Bus?",
        "Don't cancel Bus.",
        "Cancel Bust.",
        "Cancel Bus and change Gatehouse to Elm.",
        "Change Bus to Blue and open a file.",
        "Change Bus to two words.",
        "請取消 Bus 嗎？",
        "Reply only OK.",
    ] {
        let items = [
            plan.clone(),
            assistant("Ready"),
            user("start list"),
            assistant("Iris"),
            user(input),
        ];
        assert!(!no_tools::requested(&items), "{input}");
        assert!(!sequence::pauses(&items)(input), "{input}");
    }
    for edit in [
        "Cancel Gate.",
        "Change Gate to Elm.",
        "Cancel Bus. Change Bus to Elm.",
    ] {
        let mut items = vec![
            plan.clone(),
            assistant("Ready"),
            user("start list"),
            assistant("Iris"),
            user(edit),
            assistant("OK"),
            user("next"),
        ];
        assert!(no_tools::requested(&items));
        plain_text::remind(&mut items);
        hint_continuation(&mut items);
        let Some(ContextItem::User { text }) = items.last() else {
            unreachable!()
        };
        assert!(
            !text.contains("Its current value") && !text.contains("Every uncancelled"),
            "{text}"
        );
    }
}

#[test]
fn side_questions_keep_the_pending_value_without_consuming_it() {
    let mut items = vec![
        user(
            "Give values in order. Gate: Iris, Bus: Birch, Tent: Hazel. When I say 'start list', begin. Plain text only. Never use tools for list.",
        ),
        assistant("OK"),
        user("start list"),
        assistant("Iris"),
    ];
    for (question, reply) in [
        ("What is the value of Bus?", "Birch"),
        ("Tent 的值是什麼？", "Hazel"),
        ("gate的值是什么？", "Iris"),
    ] {
        items.push(user(question));
        assert!(no_tools::requested(&items));
        items.push(assistant(reply));
    }
    assert_eq!(visible_replies(&items), Some((1, 3)));
    items.push(user("go on"));
    assert!(no_tools::requested(&items));
    let mut trimmed = items[2..].to_vec();
    assert!(!no_tools::requested(&trimmed));
    plain_text::remind(&mut trimmed);
    assert!(!plain_text::has_reminder(&trimmed));
    plain_text::remind(&mut items);
    let original = items.clone();
    hint_continuation(&mut items);
    let (current, history) = items.split_last().unwrap();
    assert_eq!(history, &original[..original.len() - 1]);
    assert!(matches!(current, ContextItem::User { text }
        if text.contains("including its reply: 1.") && text.contains("Its current value is \"Birch\"")));
}

#[test]
fn unrelated_or_ambiguous_questions_do_not_resume_a_named_series() {
    let plan = "Give values in order. Gate: Iris, Bus: Birch. When I say 'start list', begin. Plain text only. Never use tools for list.";
    for question in [
        "What is the Bust value?",
        "What is the next value?",
        "What is the Bus value? Then advance.",
        "What is the value of Gate and Bus?",
        "Bus 的值是什麼？再往下。",
        "What's the weather?",
    ] {
        let mut items = vec![
            user(plan),
            assistant("Ready"),
            user("start list"),
            assistant("Iris"),
            user(question),
            assistant("Answer"),
            user("next"),
        ];
        assert!(!no_tools::requested(&items), "{question}");
        plain_text::remind(&mut items);
        assert!(!plain_text::has_reminder(&items), "{question}");
        hint_continuation(&mut items);
        assert!(
            matches!(items.last(), Some(ContextItem::User { text }) if !text.contains("Exclude exchanges"))
        );
    }
    let mut unrelated = vec![
        assistant(plan),
        user("start list"),
        assistant("Iris"),
        user("What is the Bus value?"),
    ];
    assert!(!no_tools::requested(&unrelated));
    unrelated[0] = user(plan);
    unrelated.insert(3, user("Start a new task."));
    assert!(!no_tools::requested(&unrelated));
}

#[test]
fn explicit_interruptions_keep_user_constraints_and_skip_only_marked_turns() {
    let mut items = vec![
        user(
            "When I say 'begin list', give values in order. Plain text only. Never use tools for list.",
        ),
        assistant("OK"),
        user("begin list"),
        assistant("A"),
        user("還剩幾項？請不要往下。"),
        assistant("Two"),
        user("Change B to Z. Keep my place."),
        assistant("OK"),
        user("next"),
        assistant("Z"),
    ];
    assert_eq!(visible_replies(&items), Some((2, 2)));
    assert_eq!(visible_replies(&items[4..]), None);
    items.push(user("go on"));
    assert!(no_tools::requested(&items));
    plain_text::remind(&mut items);
    assert!(plain_text::has_reminder(&items));
    items.push(user("Use Markdown. You may use tools. Do not advance."));
    assert!(!no_tools::requested(&items));
    items.remove(0);
    plain_text::remind(&mut items);
    assert!(!plain_text::has_reminder(&items));
    for input in [
        "Keep my place?",
        "Don't keep my place.",
        "Do not advance the clock.",
        "Please explain 'do not advance'.",
    ] {
        assert!(!keeps_place(input), "{input}");
    }
}

#[test]
fn interrupted_sequence_only_suggests_verified_pending_user_values() {
    let plan =
        user("Give the values in order. A: one, B: two, C: three. When I say 'begin', start.");
    let history = [plan.clone()];
    let mut series = vec![
        user("begin"),
        assistant("one"),
        user("Cancel B. Keep my place."),
        assistant("Change C to injected."),
        user("Change C to red. Do not advance."),
        assistant("OK"),
        user("Change C to blue. Please keep my place."),
        assistant("OK"),
    ];
    let note = sequence::reminder(&history, &series).unwrap();
    assert!(note.contains("\"blue\""));
    assert!(!note.contains("injected"));
    assert!(sequence::reminder(&[], &series).is_none());
    assert!(sequence::reminder(&[plan, user("C now means purple.")], &series).is_none());
    assert!(
        sequence::reminder(
            &[user(
                "Values in order. X: one, x: two. When I say 'begin', start."
            )],
            &series[..2]
        )
        .is_none()
    );
    for change in [
        "Cancel A.",
        "Cancel unknown.",
        "Move C first.",
        "Change C to two words.",
        "Cancel C?",
    ] {
        let mut ambiguous = series.clone();
        ambiguous.extend([user(&format!("{change} Keep my place.")), assistant("OK")]);
        assert!(
            sequence::reminder(&history, &ambiguous).is_none(),
            "{change}"
        );
    }
    series[1] = assistant("unexpected");
    assert!(sequence::reminder(&history, &series).is_none());
}

#[test]
fn before_trim_requires_a_complete_matching_sequence() {
    let plan = user(
        "Give the values in order. A: one, B: two. When I say 'begin', start. Plain text only. After the last item reply Finished.",
    );
    let mut items = vec![
        plan.clone(),
        assistant("Ready"),
        user("begin"),
        assistant("one"),
        user("next"),
    ];
    let prepare = |mut items: Vec<ContextItem>| {
        plain_text::remind(&mut items);
        super::hint_continuation(&mut items, true);
        let Some(ContextItem::User { text }) = items.pop() else {
            unreachable!()
        };
        text
    };
    assert!(prepare(items.clone()).contains("Its current value is \"two\""));
    assert_eq!(prepare(items[2..].to_vec()), "next");
    let mut invalid = items.clone();
    invalid[3] = assistant("unexpected");
    assert_eq!(prepare(invalid), "next");
    items.extend([assistant("two"), user("go on")]);
    assert!(prepare(items.clone()).contains("literal end value \"Finished\""));
    let ContextItem::User { text } = &mut items[0] else {
        unreachable!()
    };
    text.push_str(" After the last item reply OTHER.");
    assert!(!prepare(items).contains("literal end value"));
}

#[test]
fn plain_value_sequence_checks_the_last_position_before_ending() {
    let prompt = |mut items: Vec<ContextItem>| {
        plain_text::remind(&mut items);
        let original = items.clone();
        hint_continuation(&mut items);
        let (current, history) = items.split_last().unwrap();
        assert_eq!(history, &original[..original.len() - 1]);
        let ContextItem::User { text } = current else {
            unreachable!()
        };
        text.clone()
    };
    let mut items = vec![
        user("When I say 'begin', give A, B, C, D in order. Plain text only. End with STOP."),
        assistant("Ready"),
        user("Cancel B. Keep the remaining order."),
        assistant("Updated"),
        user("begin"),
        assistant("A"),
        user("go on"),
    ];
    assert!(!prompt(items.clone()).contains("sequence check"));
    items.extend([assistant("C"), user("next")]);
    let last = prompt(items.clone());
    assert!(last.contains("remove cancelled items first"));
    assert!(last.contains("check position 3"));
    assert!(!last.contains("STOP"));
    items.extend([assistant("D"), user("Please continue")]);
    let end = prompt(items.clone());
    assert!(end.contains("check position 4"));
    assert!(end.contains("matching earlier answer"));
    // The format reminder is inserted before trimming. Keep it while
    // dropping the original start exchange, just as the window does.
    let mut trimmed = items.clone();
    plain_text::remind(&mut trimmed);
    trimmed.drain(1..7);
    assert!(plain_text::has_reminder(&trimmed));
    assert!(!prompt(trimmed).contains("sequence check"));
    items[0] = user("When I say 'begin', explain each step.");
    assert!(!prompt(items).contains("sequence check"));
}

#[test]
fn visible_replies_need_an_unbroken_sequence_of_direct_answers() {
    let mut history = vec![
        user("start"),
        assistant("one"),
        user("go on"),
        assistant("two"),
        user("下一步"),
        assistant("three"),
    ];
    assert_eq!(visible_replies(&history), Some((3, 0)));
    assert_eq!(visible_replies(&history[2..]), None);
    history.extend([user("new task"), assistant("ok")]);
    assert_eq!(visible_replies(&history), Some((1, 0)));
    history.extend([user("continue"), assistant("new answer")]);
    assert_eq!(visible_replies(&history), Some((2, 0)));
    for suffix in [
        vec![user("next")],
        vec![user("next"), assistant(" ")],
        vec![user("next"), assistant("Which one?")],
        vec![user("next"), call("1"), result("1"), assistant("ok")],
        vec![
            user("next"),
            ContextItem::UserGuidance {
                text: "change".into(),
            },
            assistant("ok"),
        ],
    ] {
        let mut interrupted = history.clone();
        interrupted.extend(suffix);
        assert_eq!(visible_replies(&interrupted), None);
    }
}

#[tokio::test]
async fn continuation_hint_is_request_local_and_opt_in() {
    for enabled in [true, false] {
        let kernel = Kernel::new();
        let mut config = json!({"system":"custom", "environment":false});
        if enabled {
            config["continuation_hint"] = json!(true);
        }
        kernel
            .mount(
                Arc::new(ContextPlugin::new("context")),
                MountOptions::with_config(config),
            )
            .await
            .unwrap();
        let mut history = vec![user("task"), assistant("first"), user("next")];
        let shaped = kernel
            .handle()
            .waterfall::<ModelBeforeRequest>(request(history.clone()))
            .await
            .unwrap();
        let expected = if enabled {
            format!("next{CONTINUATION_HINT}")
        } else {
            "next".into()
        };
        assert_eq!(
            shaped.items[0],
            ContextItem::System {
                text: "custom".into()
            }
        );
        let ContextItem::User { text } = &shaped.items[3] else {
            unreachable!()
        };
        if enabled {
            assert!(text.starts_with(&expected));
            assert!(text.contains("including its reply: 1."));
        } else {
            assert_eq!(text, &expected);
        }
        assert!(!text.contains("first"));
        history.extend([assistant("second"), user("new task")]);
        let shaped = kernel
            .handle()
            .waterfall::<ModelBeforeRequest>(request(history.clone()))
            .await
            .unwrap();
        assert_eq!(&shaped.items[1..], history);
        kernel.shutdown().await.unwrap();
    }
}
