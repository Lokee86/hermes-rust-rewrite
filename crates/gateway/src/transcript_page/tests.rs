use super::*;
use serde_json::json;

fn select(
    visible: Range<usize>,
    scope: Scope<'_>,
    request: Request<'_>,
    project: impl FnOnce(Range<usize>) -> Vec<Value>,
) -> Result<(Window, Vec<Value>), &'static str> {
    super::select(
        visible,
        scope,
        request,
        |row| usize::try_from(row).ok()?.checked_sub(1),
        project,
    )
}

fn window(
    messages: &[Value],
    scope: Scope<'_>,
    request: Request<'_>,
) -> Result<Window, &'static str> {
    select(0..messages.len(), scope, request, |range| {
        messages[range].to_vec()
    })
    .map(|(window, _)| window)
}

fn rows(turn: &str, from: usize, to: usize) -> Vec<Value> {
    (from..to)
        .map(|index| json!({"row_id": index + 1, "message_id": format!("{turn}-row-{index}")}))
        .collect()
}

const CHAT: Scope<'static> = Scope {
    profile: "default",
    session: "chat",
    view: View::Display,
};

fn latest(limit: usize, before_cursor: Option<&str>) -> Request<'_> {
    Request {
        latest: true,
        limit,
        offset: 0,
        before_cursor,
    }
}

#[test]
fn projection_visits_only_the_page_and_one_cursor_row() {
    let scope = Scope {
        view: View::Active,
        ..CHAT
    };
    let visible = 5_000..1_000_000;
    let (newest, page) = select(visible.clone(), scope, latest(3, None), |range| {
        assert_eq!(range, 999_997..1_000_000);
        rows("t", range.start, range.end)
    })
    .unwrap();
    assert_eq!(page, rows("t", 999_997, 1_000_000));
    let before = latest(2, newest.next_cursor.as_deref());
    let (older, page) = select(visible.clone(), scope, before, |range| {
        assert_eq!(range, 999_995..999_998);
        rows("t", range.start, range.end)
    })
    .unwrap();
    assert_eq!(page, rows("t", 999_995, 999_997));
    assert_eq!((older.start, older.end), (994_995, 994_997));
    assert!(older.has_more);
    // Compaction can hide the cursor row, even with the same view and chat.
    assert_eq!(
        select(999_998..1_000_000, scope, before, |_| panic!(
            "hidden row projected"
        )),
        Err(STALE)
    );
    assert_eq!(
        select(visible, scope, before, |range| {
            let mut result = rows("t", range.start, range.end);
            result.last_mut().unwrap()["content"] = json!("edited");
            result
        }),
        Err(STALE)
    );
}

#[test]
fn every_partial_turn_matches_the_full_transcript_with_original_ids_and_dates() {
    let history: History = serde_json::from_value(json!({
        "version":1, "summary":{"through":1,"text":"compressed"},
        "turns":[
            {"prompt":"earlier","model":"m","entries":[],"status":{"state":"complete"}},
            {"prompt":"task","model":"m","status":{"state":"complete"},
             "message_times":[null,3250000000_i64,null,null],
             "entries":[
                {"role":"assistant","text":"calling","calls":[{"id":"x","name":"test","arguments":"{}"}]},
                {"role":"tool","id":"x","name":"test","result":"output","approved":true},
                {"role":"user","text":"follow-up"}
             ]},
            {"prompt":"last","model":"m","entries":[],"status":{"state":"running"}}
        ]
    })).unwrap();
    let mut authority = Authority::default();
    authority.restored_times.insert(2, 5_000_000_000);
    authority.receipts.push_back(serde_json::from_value(json!({
        "id":"receipt", "text":"task","attachments":[],"model":"m",
        "options":mercury_engine::models::GenerationOptions::default(), "sequence":1,"generation":1,
        "status":"complete","turn_index":1,"admitted_ns":2500000000_i64
    })).unwrap());
    let authority = Some(&authority);
    let full = crate::transcript(CHAT.session, &history, authority);
    assert_eq!(full.len(), 6);
    assert_eq!(full[0]["compacted"], 1);
    assert_eq!(full[2]["timestamp"], 3.25);
    assert_eq!(full[2]["tool_calls"][0]["id"], "x");
    assert_eq!(full[3]["message_id"], "receipt-row-2");
    assert_eq!(full[3]["timestamp"], 2.5);
    assert_eq!(full[4]["role"], "user");
    assert_eq!(full[5]["timestamp"], 5.0);
    for start in 0..=full.len() {
        for end in start..=full.len() {
            assert_eq!(
                project(CHAT.session, &history, authority, start..end),
                full[start..end],
                "rows {start}..{end}"
            );
        }
    }
    let scope = Scope {
        view: View::Active,
        ..CHAT
    };
    let (newest, page) = read(&history, authority, scope, latest(3, None)).unwrap();
    assert_eq!(page, full[3..]);
    let (oldest, page) = read(
        &history,
        authority,
        scope,
        latest(3, newest.next_cursor.as_deref()),
    )
    .unwrap();
    assert_eq!(page, full[1..3]);
    assert!(!oldest.has_more);
    assert!(oldest.next_cursor.is_none());
    let (_, page) = read(
        &history,
        authority,
        scope,
        Request {
            latest: false,
            offset: 1,
            limit: 2,
            before_cursor: None,
        },
    )
    .unwrap();
    assert_eq!(page, full[2..4]);
}

/// Run with `--ignored --nocapture` to compare projection strategies on the same
/// in-memory history. Keep timing thresholds out of the correctness suite.
#[test]
#[ignore = "manual in-memory projection benchmark"]
fn compare_transcript_projection() {
    use std::hint::black_box;
    use std::time::Instant;

    let mut history = History::default();
    let turn: mercury_engine::Turn = serde_json::from_value(json!({
        "prompt":"question", "model":"fixture", "status":{"state":"complete"},
        "entries":[
            {"role":"assistant","text":"checking","calls":[]},
            {"role":"tool","id":"x","name":"test","result":"x".repeat(1024),"approved":true}
        ]
    }))
    .unwrap();
    history.turns.resize(10_000, turn);
    let request = latest(120, None);
    let full = || {
        let all = crate::transcript(CHAT.session, &history, None);
        select(0..all.len(), CHAT, request, |range| {
            all.into_iter()
                .skip(range.start)
                .take(range.len())
                .collect()
        })
        .unwrap()
    };
    let paged = || read(&history, None, CHAT, request).unwrap();
    assert_eq!(full(), paged());
    let measure = |run: &dyn Fn() -> (Window, Vec<Value>)| {
        let start = Instant::now();
        drop(black_box(run()));
        start.elapsed()
    };
    let mut timings = (Vec::new(), Vec::new());
    for sample in 0..9 {
        if sample % 2 == 0 {
            timings.0.push(measure(&full));
            timings.1.push(measure(&paged));
        } else {
            timings.1.push(measure(&paged));
            timings.0.push(measure(&full));
        }
    }
    timings.0.sort_unstable();
    timings.1.sort_unstable();
    eprintln!(
        "30,000 rows, latest 120, median of 9 runs. Full {:?}, paged {:?}",
        timings.0[4], timings.1[4]
    );
}

#[test]
fn native_latest_cursor_stays_on_its_row_after_an_append_and_reopen() {
    let mut history: History = serde_json::from_value(json!({
        "version":1, "turns":[
            {"prompt":"old","model":"m","entries":[],"status":{"state":"complete"}},
            {"prompt":"middle","model":"m","entries":[],"status":{"state":"complete"}},
            {"prompt":"new","model":"m","entries":[],"status":{"state":"complete"}}
        ]
    })).unwrap();
    let authority = Authority::default();
    let (page, next) = stored(&history, &authority, CHAT, true, 1, None).unwrap();
    assert_eq!(page[0]["text"], "new");
    let cursor = next.as_deref().unwrap();
    let mut incoming = history.turns[2].clone();
    incoming.prompt = "arrived later".into();
    history.turns.push(incoming);
    let reopened = serde_json::from_value(serde_json::to_value(history).unwrap()).unwrap();
    let (older, next) = stored(&reopened, &authority, CHAT, true, 2, Some(cursor)).unwrap();
    assert_eq!(older[0]["text"], "middle");
    assert_eq!(older[1]["text"], "old");
    assert!(next.is_none());
    let (legacy, next) = stored(&reopened, &authority, CHAT, true, 1, Some("1")).unwrap();
    assert_eq!(legacy, page);
    assert_eq!(next.as_deref(), Some(cursor));
    assert!(stored(&reopened, &authority, CHAT, false, 2, Some(cursor)).is_err());
    let other = Scope { session: "branch", ..CHAT };
    assert_eq!(
        stored(&reopened, &authority, other, true, 2, Some(cursor)),
        Err("cursor was not issued by this read")
    );
}

#[test]
fn backward_pages_cover_every_row_once_while_new_rows_arrive() {
    let mut messages = rows("t", 0, 10);
    let newest = window(&messages, CHAT, latest(4, None)).unwrap();
    assert_eq!((newest.start, newest.end, newest.has_more), (6, 10, true));
    messages.extend(rows("t", 10, 13));
    let cursor = newest.next_cursor.unwrap();
    let middle = window(&messages, CHAT, latest(4, Some(&cursor))).unwrap();
    assert_eq!((middle.start, middle.end, middle.has_more), (2, 6, true));
    let cursor = middle.next_cursor.unwrap();
    let oldest = window(&messages, CHAT, latest(4, Some(&cursor))).unwrap();
    assert_eq!(
        oldest,
        Window {
            start: 0,
            end: 2,
            has_more: false,
            next_cursor: None
        }
    );
}

#[test]
fn a_recreated_named_profile_cannot_reuse_the_original_cursor() {
    let root = tempfile::tempdir().unwrap();
    let registry = mercury_library::Library::open(root.path()).unwrap();
    let home = registry.create_profile("work").unwrap().path;
    let profile = mercury_library::Library::open(&home).unwrap();
    let key = profile_key(&profile);
    let scope = Scope {
        profile: &key,
        ..CHAT
    };
    let messages = rows("t", 0, 3);
    let cursor = window(&messages, scope, latest(1, None))
        .unwrap()
        .next_cursor
        .unwrap();
    let encoded = Cursor::decode(&cursor).unwrap();
    assert_eq!(encoded.profile, key);
    assert!(!key.contains(profile.root().to_str().unwrap()));
    assert!(!key.contains(profile.identity().unwrap()));
    drop(profile);

    registry.delete_profile("work").unwrap();
    assert_eq!(registry.create_profile("work").unwrap().path, home);
    let replacement = mercury_library::Library::open(&home).unwrap();
    let other = Scope {
        profile: &profile_key(&replacement),
        ..CHAT
    };
    assert_eq!(
        window(&messages, other, latest(1, Some(&cursor))),
        Err("before_cursor belongs to a different chat")
    );
}

#[test]
fn a_cursor_is_refused_by_another_profile_chat_view_or_a_rewritten_turn() {
    let messages = rows("t", 0, 6);
    let cursor = window(&messages, CHAT, latest(2, None))
        .unwrap()
        .next_cursor
        .unwrap();
    let elsewhere = [
        Scope {
            profile: "work",
            ..CHAT
        },
        Scope {
            session: "branch",
            ..CHAT
        },
    ];
    for scope in elsewhere {
        assert_eq!(
            window(&messages, scope, latest(2, Some(&cursor))),
            Err("before_cursor belongs to a different chat")
        );
    }
    let active = Scope {
        view: View::Active,
        ..CHAT
    };
    assert_eq!(
        window(&messages, active, latest(2, Some(&cursor))),
        Err("before_cursor was made for a different transcript view")
    );
    let mut rewritten = rows("t", 0, 4);
    rewritten.extend(rows("retry", 4, 6));
    assert_eq!(
        window(&rewritten, CHAT, latest(2, Some(&cursor))),
        Err("before_cursor no longer matches this transcript")
    );
    assert_eq!(
        window(&rows("t", 0, 4), CHAT, latest(2, Some(&cursor))),
        Err("before_cursor no longer matches this transcript"),
        "a transcript cut short no longer holds the row"
    );
    for text in ["", "not-a-cursor", &URL_SAFE_NO_PAD.encode("{}")] {
        assert_eq!(
            window(&messages, CHAT, latest(2, Some(text))),
            Err("before_cursor is not a transcript cursor")
        );
    }
}

#[test]
fn a_cursor_naming_row_zero_or_another_version_is_refused() {
    let messages = rows("t", 0, 3);
    let forged = |v: u8, row: u64| {
        Cursor {
            v,
            row,
            ..Cursor::at(CHAT, &messages[0]).unwrap()
        }
        .encode()
    };
    assert_eq!(
        window(&messages, CHAT, latest(2, Some(&forged(1, 1)))).map(|page| page.end),
        Ok(0)
    );
    assert_eq!(
        window(&messages, CHAT, latest(2, Some(&forged(1, 0)))),
        Err("before_cursor no longer matches this transcript")
    );
    assert_eq!(
        window(&messages, CHAT, latest(2, Some(&forged(2, 1)))),
        Err("before_cursor is not a transcript cursor")
    );
}

#[test]
fn a_cursor_needs_a_latest_read_without_an_offset() {
    let messages = rows("t", 0, 6);
    let cursor = window(&messages, CHAT, latest(2, None))
        .unwrap()
        .next_cursor
        .unwrap();
    let oldest = Request {
        latest: false,
        ..latest(2, Some(&cursor))
    };
    assert_eq!(
        window(&messages, CHAT, oldest),
        Err("before_cursor pages backward and needs order=latest")
    );
    let offset = Request {
        offset: 1,
        ..latest(2, Some(&cursor))
    };
    assert_eq!(
        window(&messages, CHAT, offset),
        Err("before_cursor is incompatible with offset")
    );
}

#[test]
fn offset_reads_still_page_and_say_whether_rows_remain() {
    let messages = rows("t", 0, 6);
    let forward = |offset, limit| {
        window(
            &messages,
            CHAT,
            Request {
                latest: false,
                limit,
                offset,
                before_cursor: None,
            },
        )
        .unwrap()
    };
    assert_eq!(
        forward(2, 3),
        Window {
            start: 2,
            end: 5,
            has_more: true,
            next_cursor: None
        }
    );
    assert!(!forward(3, 3).has_more);
    let skipped = Request {
        offset: 2,
        ..latest(2, None)
    };
    let page = window(&messages, CHAT, skipped).unwrap();
    assert_eq!((page.start, page.end, page.has_more), (2, 4, true));
    let cursor = page.next_cursor.unwrap();
    assert_eq!(
        window(&messages, CHAT, latest(5, Some(&cursor))).map(|page| (page.start, page.end)),
        Ok((0, 2))
    );
    let empty = window(&messages, CHAT, latest(0, None)).unwrap();
    assert_eq!((empty.has_more, empty.next_cursor), (true, None));
}

#[test]
fn long_transcripts_construct_only_the_returned_json_and_one_cursor_anchor() {
    // Count actual JSON projections, not elapsed time. A huge last turn
    // exercises skipping inside a turn as well as between turns.
    let mut history = History::default();
    let mut turn: mercury_engine::Turn = serde_json::from_value(json!({
        "prompt": "question", "model": "fixture", "status": {"state":"complete"},
        "entries": [{"role":"assistant","text":"answer","calls":[]}]
    }))
    .unwrap();
    history.turns.resize(2_000, turn.clone());
    turn.entries.resize(6_000, turn.entries[0].clone());
    history.turns.push(turn);
    PROJECTED.set(0);
    let mut cursor = None;
    let mut end = 10_001usize;
    for page in 0..80 {
        let limit = 127;
        let (window, rows) = read(&history, None, CHAT, latest(limit, cursor.as_deref())).unwrap();
        let start = end.saturating_sub(limit);
        assert_eq!((window.start, window.end), (start, end));
        assert_eq!(rows.len(), end - start);
        assert_eq!(rows[0]["row_id"], start + 1);
        assert_eq!(rows.last().unwrap()["row_id"], end);
        assert_eq!(PROJECTED.replace(0), rows.len() + usize::from(page > 0));
        assert_eq!(window.has_more, start > 0);
        cursor = window.next_cursor;
        if start == 0 {
            assert!(cursor.is_none());
            return;
        }
        assert!(cursor.is_some());
        end = start;
    }
    panic!("backward paging did not reach the first row");
}
