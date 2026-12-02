//! Regressions for composer input, image fetch bookkeeping and message text parsing
//! (#206, #217, #220).

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use zalo_rust::gui::{debounce_paste_trigger, parse_inline_md_runs, take_stale_inflight_fetches};

#[test]
fn pr220_one_ctrl_v_fires_paste_once_even_when_both_detectors_report_it() {
    let mut last = None;
    // Win32 key-edge probe sees the key a frame before winit delivers `Key::V`.
    assert!(debounce_paste_trigger(true, 1_000, &mut last));
    assert!(!debounce_paste_trigger(true, 1_016, &mut last));
    assert!(!debounce_paste_trigger(true, 1_250, &mut last));
    assert_eq!(last, Some(1_000));
}

#[test]
fn pr220_separate_pastes_after_the_echo_window_still_fire() {
    let mut last = None;
    assert!(debounce_paste_trigger(true, 0, &mut last));
    assert!(!debounce_paste_trigger(false, 100, &mut last));
    assert!(debounce_paste_trigger(true, 1_000, &mut last));
    assert_eq!(last, Some(1_000));
}

#[test]
fn pr220_no_trigger_never_updates_state() {
    let mut last = None;
    assert!(!debounce_paste_trigger(false, 5, &mut last));
    assert_eq!(last, None);
}

#[test]
fn pr217_silently_lost_fetch_becomes_stale_after_timeout() {
    let t0 = Instant::now();
    let mut started = HashMap::from([("thumb_a".to_string(), t0)]);
    let loading = HashSet::from(["thumb_a".to_string()]);
    let failures = HashMap::new();

    let early = take_stale_inflight_fetches(
        &mut started,
        &loading,
        &failures,
        t0 + Duration::from_secs(10),
        Duration::from_secs(60),
    );
    assert!(early.is_empty());

    let late = take_stale_inflight_fetches(
        &mut started,
        &loading,
        &failures,
        t0 + Duration::from_secs(61),
        Duration::from_secs(60),
    );
    assert_eq!(late, vec!["thumb_a".to_string()]);
    assert!(started.is_empty(), "a stale key is reported once");
}

#[test]
fn pr217_answered_or_finished_fetches_are_not_reported() {
    let t0 = Instant::now();
    let mut started = HashMap::from([
        ("thumb_done".to_string(), t0),
        ("thumb_failed".to_string(), t0),
    ]);
    // `thumb_done` was uploaded (left `loading`); `thumb_failed` got a failure event.
    let loading = HashSet::from(["thumb_failed".to_string()]);
    let failures = HashMap::from([(
        "thumb_failed".to_string(),
        (1u8, t0 + Duration::from_secs(5)),
    )]);

    let stale = take_stale_inflight_fetches(
        &mut started,
        &loading,
        &failures,
        t0 + Duration::from_secs(120),
        Duration::from_secs(60),
    );
    assert!(stale.is_empty());
    assert!(!started.contains_key("thumb_done"));
}

#[test]
fn pr206_inline_parser_never_splits_vietnamese_multibyte_text() {
    let samples = [
        "Chào @Nguyễn Văn Ánh, ảnh đây nhé!",
        "*đậm* _nghiêng_ ~~gạch~~ `mã` @Tất cả ơi",
        "@ữ",
        "ứ*",
        "https://ví-dụ.vn/ảnh đẹp",
        "[liên kết](https://example.com/đường-dẫn)",
        "__ê__ **ố** _ạ_ *ừ*",
    ];
    for text in samples {
        for zalo_bold in [true, false] {
            // Every prefix ending on a char boundary must parse without panicking.
            for (idx, _) in text.char_indices().chain(std::iter::once((text.len(), ' '))) {
                let _ = parse_inline_md_runs(&text[..idx], zalo_bold);
            }
        }
    }
}
