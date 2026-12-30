//! Pure parser tests: never poll ports, invoke PowerShell, or launch the GUI.
use super::{services, Mode, Snapshot};
use serde_json::{json, Value};

fn complete_status() -> Value {
    let svc: serde_json::Map<String, Value> = services()
        .iter()
        .map(|s| (s.id.to_owned(), json!({ "up": false, "ms": -1 })))
        .collect();
    json!({ "svc": svc, "cli": false, "elevated": false })
}

fn parse(value: &Value) -> Snapshot {
    Snapshot::from_status_json(&value.to_string())
}

fn assert_unknown(snapshot: &Snapshot) {
    for s in services() {
        assert_eq!(snapshot.service_state(s.id), None, "{}", s.id);
    }
    assert!(!snapshot.states_known());
    assert_eq!(snapshot.mode, None);
    assert_eq!(snapshot.cli, None);
    assert_eq!(snapshot.elevated, None);
}

#[test]
fn nested_true_and_false_are_read_from_up_not_latency() {
    let mut value = complete_status();
    value["svc"]["berthd"] = json!({ "up": true, "ms": 0 });
    // A failed HTTP ping does not override the producer's listener status.
    value["svc"]["comfyui"] = json!({ "up": true, "ms": -1 });
    value["svc"]["llm"] = json!({ "up": false, "ms": 12 });
    value["cli"] = json!(true);
    let snapshot = parse(&value);
    assert_eq!(snapshot.service_state("comfyui"), Some(true));
    assert_eq!(snapshot.service_state("llm"), Some(false));
    assert_eq!(snapshot.service_state("not-a-service"), None);
    assert!(snapshot.states_known());
    // ComfyUI alone is no longer a mode: 그림 모드 is Forge Neo, and ComfyUI
    // belongs to 스튜디오 모드. Reporting Art here would put the accent on an engine
    // the 그림 button no longer starts.
    assert_eq!(snapshot.mode, None);
    assert_eq!(snapshot.cli, Some(true));
    assert_eq!(snapshot.elevated, Some(false));
}

#[test]
fn forge_alone_is_art_mode_and_comfyui_alone_is_not() {
    let mut forge_only = complete_status();
    forge_only["svc"]["forge"]["up"] = json!(true);
    assert_eq!(parse(&forge_only).mode, Some(Mode::by_id("art").unwrap()));

    let mut comfy_only = complete_status();
    comfy_only["svc"]["comfyui"]["up"] = json!(true);
    assert_eq!(parse(&comfy_only).mode, None);

    // Forge beside ComfyUI is the mix the presets do not describe, because the two
    // share the card and only a mode switch is supposed to move between them.
    let mut both = complete_status();
    both["svc"]["forge"]["up"] = json!(true);
    both["svc"]["comfyui"]["up"] = json!(true);
    assert_eq!(parse(&both).mode, None);
}

#[test]
fn every_mode_wants_the_daemon() {
    // Regression: 그림 모드 was once &["forge"], so switching to it stopped berthd.
    // The window then showed "확인 불가" and the next Berth start had to bring the
    // daemon back (measured 2026-11-11 03:56:32).
    for mode in Mode::all() {
        assert!(
            mode.services().contains(&"berthd"),
            "{} must want berthd",
            mode.label()
        );
    }
    // Minimal is the mode that exists to empty the card, so it asks for the daemon
    // and nothing else.
    assert_eq!(Mode::by_id("minimal").unwrap().services(), &["berthd"]);
}

#[test]
fn all_known_false_is_not_unknown() {
    let snapshot = parse(&complete_status());
    for s in services() {
        assert_eq!(snapshot.service_state(s.id), Some(false));
    }
    assert!(snapshot.states_known());
    assert_eq!(snapshot.mode, Some(Mode::by_id("minimal").unwrap()));
}

#[test]
fn missing_service_does_not_turn_into_stopped_or_minimal() {
    let mut value = complete_status();
    value["svc"].as_object_mut().unwrap().remove("comfyui");
    let snapshot = parse(&value);
    assert_eq!(snapshot.service_state("comfyui"), None);
    assert_eq!(snapshot.service_state("llm"), Some(false));
    assert!(!snapshot.states_known());
    assert_eq!(snapshot.mode, None);
}

#[test]
fn missing_or_null_up_and_privilege_flags_remain_unknown() {
    let snapshot = parse(&json!({ "svc": {
        "comfyui": { "ms": 10 },
        "llm": { "up": null, "ms": -1 },
        "ollama": { "up": false }
    }}));
    assert_eq!(snapshot.service_state("comfyui"), None);
    assert_eq!(snapshot.service_state("llm"), None);
    assert_eq!(snapshot.service_state("ollama"), Some(false));
    assert_eq!(snapshot.cli, None);
    assert_eq!(snapshot.elevated, None);
    assert_eq!(snapshot.mode, None);
    assert_unknown(&parse(&json!({})));
    assert_unknown(&parse(&json!({ "cli": null, "elevated": null })));
}

#[test]
fn malformed_json_and_wrong_shapes_fail_closed_to_unknown() {
    for text in ["", "{", "[]", "null", "status: {\"svc\":{}}", "{} trailing"] {
        assert_unknown(&Snapshot::from_status_json(text));
    }
    for value in [
        json!({ "svc": null }),
        json!({ "svc": [] }),
        json!({ "svc": { "comfyui": true } }),
        json!({ "svc": { "comfyui": { "up": "false" } } }),
        json!({ "svc": { "comfyui": { "up": "true" } } }),
        json!({ "svc": { "comfyui": { "up": 1 } } }),
    ] {
        assert_unknown(&parse(&value));
    }
}

#[test]
fn a_wrong_auth_flag_type_does_not_erase_a_valid_service_reading() {
    // Regression: both flags used to be plain Option<bool>, so a single unexpected
    // "cli": "yes" failed the whole document and every service looked unknown.
    let snapshot = parse(&json!({
        "svc": { "comfyui": { "up": true, "ms": 3 }, "llm": { "up": false } },
        "cli": "yes",
        "elevated": 1
    }));
    assert_eq!(snapshot.service_state("comfyui"), Some(true));
    assert_eq!(snapshot.service_state("llm"), Some(false));
    assert_eq!(snapshot.cli, None);
    assert_eq!(snapshot.elevated, None);
    assert_eq!(snapshot.mode, None); // the other services are still unknown
}

#[test]
fn unrelated_strings_and_legacy_flat_fields_cannot_report_running() {
    let snapshot = parse(&json!({
        "svc": { "comfyui": { "up": false, "ms": -1 } },
        "comfyui": true,
        "nested": { "llm": true, "cli": true, "elevated": true },
        "note": "\"comfyui\":true \"llm\":true \"cli\":true \"elevated\":true",
        "cli": false,
        "elevated": false
    }));
    assert_eq!(snapshot.service_state("comfyui"), Some(false));
    assert_eq!(snapshot.service_state("llm"), None);
    assert_eq!(snapshot.cli, Some(false));
    assert_eq!(snapshot.elevated, Some(false));
    assert_eq!(snapshot.mode, None);
    assert_unknown(&parse(&json!({ "comfyui": true, "llm": true })));
}

#[test]
fn utf8_bom_whitespace_and_unused_producer_fields_are_accepted() {
    let mut value = complete_status();
    value["sys"] = json!({ "gpu_used": 0, "ram_total": 32768 });
    value["llm"] = json!({ "vram": 0, "pid": 0 });
    let text = format!(" \r\n\u{feff} {} \r\n", value);
    let snapshot = Snapshot::from_status_json(&text);
    assert!(snapshot.states_known());
    assert_eq!(snapshot.mode, Some(Mode::by_id("minimal").unwrap()));
}

#[test]
fn known_modes_preserve_existing_detection_behavior() {
    for mode in Mode::all() {
        let mut value = complete_status();
        for id in mode.services() {
            value["svc"][*id]["up"] = json!(true);
        }
        assert_eq!(parse(&value).mode, Some(mode));
    }
    let mut custom = complete_status();
    custom["svc"]["ollama"]["up"] = json!(true);
    let snapshot = parse(&custom);
    assert!(snapshot.states_known());
    assert_eq!(snapshot.mode, None);
}

#[test]
fn default_snapshot_is_unknown_before_first_poll() {
    assert_unknown(&Snapshot::default());
}

#[test]
fn prop_snapshot_from_randomized_status_payloads_preserves_unknown_invariants() {
    let mut state: u64 = 0x2026_1206_57A7_0501u64;
    let mut next_u64 = || -> u64 {
        state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    };

    let all_services = services();
    let weird_vals = [
        json!(true),
        json!(false),
        json!(null),
        json!("true"),
        json!(1),
        json!([]),
        json!({}),
    ];

    for case in 0..400 {
        let mut svc_map = serde_json::Map::new();
        let mut expected_svc: std::collections::HashMap<&'static str, Option<bool>> = std::collections::HashMap::new();
        let mut svc_type_error = false;
        for s in all_services {
            match next_u64() % 5 {
                0 => {
                    // omit service
                    expected_svc.insert(s.id, None);
                }
                1 => {
                    svc_map.insert(s.id.to_owned(), json!({ "up": true, "ms": 5 }));
                    expected_svc.insert(s.id, Some(true));
                }
                2 => {
                    svc_map.insert(s.id.to_owned(), json!({ "up": false, "ms": -1 }));
                    expected_svc.insert(s.id, Some(false));
                }
                3 => {
                    svc_map.insert(s.id.to_owned(), json!({ "up": null, "ms": 0 }));
                    expected_svc.insert(s.id, None);
                }
                _ => {
                    let v = weird_vals[(next_u64() as usize) % weird_vals.len()].clone();
                    if let Some(b) = v.as_bool() {
                        expected_svc.insert(s.id, Some(b));
                    } else if v.is_null() {
                        expected_svc.insert(s.id, None);
                    } else {
                        // ServiceStatus.up is Option<bool>, so non-bool/non-null fails serde parsing -> fail-closed unknown.
                        svc_type_error = true;
                        expected_svc.insert(s.id, None);
                    }
                    svc_map.insert(s.id.to_owned(), json!({ "up": v }));
                }
            }
        }
        // Inject unknown extra service key to verify it never leaks into Snapshot::running.
        svc_map.insert("ghost_service".to_owned(), json!({ "up": true }));

        let cli_v = weird_vals[(next_u64() as usize) % weird_vals.len()].clone();
        let elev_v = weird_vals[(next_u64() as usize) % weird_vals.len()].clone();
        let payload = json!({ "svc": svc_map, "cli": cli_v, "elevated": elev_v });
        let is_broken = case % 19 == 0;
        let is_bom = !is_broken && case % 5 == 0;
        let raw = if is_broken {
            format!("{{{}_broken", payload)
        } else if is_bom {
            format!("\u{feff}  {} \r\n", payload)
        } else {
            payload.to_string()
        };

        let snap = Snapshot::from_status_json(&raw);
        assert!(snap.running.len() <= all_services.len());
        assert_eq!(snap.service_state("ghost_service"), None);

        if is_broken || svc_type_error {
            assert_unknown(&snap);
        } else {
            // Exact 1:1 oracle check against generated input values.
            for s in all_services {
                assert_eq!(snap.service_state(s.id), expected_svc[s.id], "case {case} svc {}", s.id);
            }
            let expected_known = all_services.iter().all(|s| expected_svc[s.id].is_some());
            assert_eq!(snap.states_known(), expected_known, "case {case} states_known");
            assert_eq!(snap.cli, cli_v.as_bool(), "case {case} cli");
            assert_eq!(snap.elevated, elev_v.as_bool(), "case {case} elevated");
            if !expected_known {
                assert_eq!(snap.mode, None, "partial/unknown status must never infer a mode");
            }
            if is_bom {
                let plain = Snapshot::from_status_json(&payload.to_string());
                assert_eq!(snap.running, plain.running);
                assert_eq!(snap.mode, plain.mode);
                assert_eq!(snap.cli, plain.cli);
                assert_eq!(snap.elevated, plain.elevated);
            }
        }
    }
}
