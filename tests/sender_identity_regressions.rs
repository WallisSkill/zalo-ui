//! Sync V2 sender identity: noised-id detection, remapping, name filling and lookup caches.

use zalo_rust::store::{MessageStore, StoredMessage};

fn msg(id: &str, thread: &str, sender: &str, name: &str, outgoing: bool) -> StoredMessage {
    StoredMessage {
        msg_id: id.into(),
        thread_id: thread.into(),
        sender_id: sender.into(),
        sender_name: name.into(),
        text: "hi".into(),
        msg_type: "chat.text".into(),
        ts: 1,
        is_outgoing: outgoing,
        raw_json: String::new(),
    }
}

const NOISED: &str = "B9LSIHH9AVI16AT4EJSQH3IA3QIK33G0";

#[test]
fn noised_ids_exclude_display_names_stored_as_sender_id() {
    let mut store = MessageStore::open(":memory:").unwrap();
    store.upsert_message(&msg("1", "100", NOISED, "", false)).unwrap();
    store.upsert_message(&msg("2", "100", "Quang Huy", "", false)).unwrap();
    store.upsert_message(&msg("3", "100", "555", "", false)).unwrap();
    assert_eq!(store.noised_sender_ids().unwrap(), vec![NOISED.to_string()]);
    assert_eq!(store.noised_sender_threads().unwrap(), vec!["100".to_string()]);
}

#[test]
fn remap_and_fill_names_only_touch_matching_rows() {
    let mut store = MessageStore::open(":memory:").unwrap();
    store.upsert_message(&msg("1", "100", NOISED, "", false)).unwrap();
    store.upsert_message(&msg("2", "100", "777", "Có tên", false)).unwrap();
    store.upsert_message(&msg("3", "100", "888", "", true)).unwrap();

    let changed = store
        .remap_sender_ids(&[(NOISED.into(), "555".into(), String::new())])
        .unwrap();
    assert_eq!(changed, 1);
    assert!(store.noised_sender_ids().unwrap().is_empty());
    // Outgoing rows never need a looked-up name; named rows are left alone.
    assert_eq!(store.unnamed_sender_ids().unwrap(), vec!["555".to_string()]);

    let filled = store
        .fill_sender_names(&[("555".into(), "Lan".into()), ("777".into(), "Khác".into())])
        .unwrap();
    assert_eq!(filled, 1);
    assert!(store.unnamed_sender_ids().unwrap().is_empty());
}

#[test]
fn lookup_caches_round_trip_and_expire_negative_results() {
    let mut store = MessageStore::open(":memory:").unwrap();
    store
        .save_global_id_map(&[(NOISED.into(), "555".into())])
        .unwrap();
    assert_eq!(
        store.load_global_id_map().unwrap(),
        vec![(NOISED.to_string(), "555".to_string())]
    );

    store
        .save_sender_names(&[("555".into(), "Lan".into()), ("666".into(), String::new())], 1_000)
        .unwrap();
    let mut fresh = store.cached_sender_names(900).unwrap();
    fresh.sort();
    assert_eq!(
        fresh,
        vec![("555".to_string(), "Lan".to_string()), ("666".to_string(), String::new())]
    );
    assert!(store.cached_sender_names(1_001).unwrap().is_empty());
}

#[test]
fn senders_without_a_profile_show_as_zalo_user_not_a_number() {
    use zalo_rust::store::display_sender;
    assert_eq!(display_sender("Lan", "7244997401371076937", false), "Lan");
    assert_eq!(display_sender("", "7244997401371076937", false), "Người dùng Zalo");
    // Own messages and non-uid ids keep the stored id.
    assert_eq!(display_sender("", "7244997401371076937", true), "7244997401371076937");
    assert_eq!(display_sender("", "Quang Huy", false), "Quang Huy");
}

#[test]
fn legacy_negative_name_cache_is_dropped_once() {
    let mut store = MessageStore::open(":memory:").unwrap();
    store.save_sender_names(&[("1".into(), String::new()), ("2".into(), "An".into())], 10).unwrap();
    // First save above already ran the one-time cleanup; a new negative entry now persists.
    store.save_sender_names(&[("3".into(), String::new())], 10).unwrap();
    let mut cached = store.cached_sender_names(0).unwrap();
    cached.sort();
    assert_eq!(
        cached,
        vec![
            ("1".to_string(), String::new()),
            ("2".to_string(), "An".to_string()),
            ("3".to_string(), String::new())
        ]
    );
}
