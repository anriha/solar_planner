use serde_json::json;
use solar_controller::{
    bus::{WriteError, encode_write, encode_write_masked},
    decode::{DecodeError, Field, decode_field},
    map::{Constraint, ControlDef, EMBEDDED_MAP, Encoding, load_from_str},
};

fn def(
    name: &str,
    encoding: Encoding,
    scale: f64,
    offset: f64,
    constraint: Constraint,
) -> ControlDef {
    ControlDef {
        name: name.into(),
        address: 100,
        encoding,
        scale,
        offset,
        unit: None,
        writable: true,
        constraint,
    }
}

#[test]
fn switch_maps_bool_to_on_off_raws() {
    let d = def(
        "sw",
        Encoding::U16,
        1.0,
        0.0,
        Constraint::Switch {
            on: 1,
            off: 0,
            bitmask: None,
        },
    );
    assert_eq!(encode_write(&d, &json!(true)).unwrap(), 1);
    assert_eq!(encode_write(&d, &json!(false)).unwrap(), 0);
    assert!(matches!(
        encode_write(&d, &json!("on")),
        Err(WriteError::Invalid { ref reason, .. }) if reason.contains("true/false")
    ));
}

#[test]
fn bitmask_switch_preserves_neighbouring_flags() {
    // reg 146: bit0 = TOU master, bits1-7 weekdays (live 0x00FE), bit8 =
    // work-mode-3. Only bit0 may move.
    let map = load_from_str(EMBEDDED_MAP).unwrap();
    let tou = map
        .controls
        .iter()
        .find(|c| c.name == "tou_enabled")
        .unwrap();
    assert_eq!(
        encode_write_masked(tou, &json!(true), 0x00FE).unwrap(),
        0x00FF
    );
    assert_eq!(
        encode_write_masked(tou, &json!(false), 0x00FF).unwrap(),
        0x00FE
    );
    assert_eq!(
        encode_write_masked(tou, &json!(true), 0x01FE).unwrap(),
        0x01FF
    );
    // Without the current word a bitfield write refuses instead of clobbering.
    assert!(matches!(
        encode_write(tou, &json!(true)),
        Err(WriteError::Invalid { ref reason, .. }) if reason.contains("current register value")
    ));
    // Live 0x00FE readback masks down to "off".
    assert_eq!(
        decode_field(&Field::from(tou), &[0x00FE]).unwrap(),
        solar_controller::decode::Value::Number(0.0)
    );
}

#[test]
fn time_encodes_hhmm_both_ways() {
    let d = def("t", Encoding::U16, 1.0, 0.0, Constraint::Time);
    assert_eq!(encode_write(&d, &json!("06:30")).unwrap(), 630);
    assert_eq!(encode_write(&d, &json!("6:30")).unwrap(), 630);
    assert_eq!(encode_write(&d, &json!("23:59")).unwrap(), 2359);
    assert_eq!(encode_write(&d, &json!(1835)).unwrap(), 1835);
    assert_eq!(
        decode_field(&Field::from(&d), &[630]).unwrap(),
        solar_controller::decode::Value::Text("06:30".into())
    );
    for bad in [
        json!("24:00"),
        json!("12:60"),
        json!("1230"),
        json!("12:5"),
        json!(2360),
        json!(1860),
        json!(12.5),
        json!(true),
    ] {
        assert!(encode_write(&d, &bad).is_err(), "should reject {bad}");
    }
    assert!(matches!(
        decode_field(&Field::from(&d), &[1860]),
        Err(DecodeError::InvalidTime(1860))
    ));
}

#[test]
fn select_takes_option_value_not_label() {
    let d = def(
        "sel",
        Encoding::U16,
        1.0,
        0.0,
        Constraint::Select {
            options: vec![
                solar_controller::map::EnumOptions {
                    value: 0,
                    label: "generator".into(),
                },
                solar_controller::map::EnumOptions {
                    value: 2,
                    label: "micro_inverter".into(),
                },
            ],
        },
    );
    assert_eq!(encode_write(&d, &json!(2)).unwrap(), 2);
    // 1b: wire carries the u16 value — labels and non-member values reject.
    assert!(encode_write(&d, &json!("micro_inverter")).is_err());
    assert!(encode_write(&d, &json!(1)).is_err());
    assert!(encode_write(&d, &json!(2.0)).is_err());
}

#[test]
fn number_rejects_out_of_range_never_clamps() {
    let d = def(
        "p",
        Encoding::U16,
        1.0,
        0.0,
        Constraint::Number {
            min: 0.0,
            max: 16000.0,
            step: Some(100.0),
        },
    );
    assert_eq!(encode_write(&d, &json!(0)).unwrap(), 0);
    assert_eq!(encode_write(&d, &json!(16000)).unwrap(), 16000);
    assert!(matches!(
        encode_write(&d, &json!(16001)),
        Err(WriteError::Invalid { ref reason, .. }) if reason.contains("rejected, never clamped")
    ));
    assert!(encode_write(&d, &json!(-1)).is_err());
}

#[test]
fn number_rejects_non_representable_values() {
    let d = def(
        "fine",
        Encoding::U16,
        0.1,
        0.0,
        Constraint::Number {
            min: 0.0,
            max: 100.0,
            step: None,
        },
    );
    assert_eq!(encode_write(&d, &json!(55.5)).unwrap(), 555);
    assert!(matches!(
        encode_write(&d, &json!(55.55)),
        Err(WriteError::Invalid { ref reason, .. }) if reason.contains("not representable")
    ));
}

#[test]
fn offset_scale_roundtrip_mirrors_decode_anchor() {
    // decode anchor: raw 1165, offset 1000, scale 0.1 -> 16.5
    let d = def(
        "temp",
        Encoding::U16,
        0.1,
        1000.0,
        Constraint::Number {
            min: 0.0,
            max: 100.0,
            step: None,
        },
    );
    let raw = encode_write(&d, &json!(16.5)).unwrap();
    assert_eq!(raw, 1165);
    assert_eq!(
        decode_field(&Field::from(&d), &[raw]).unwrap(),
        solar_controller::decode::Value::Number(16.5)
    );
}

#[test]
fn s16_negatives_encode_twos_complement() {
    let d = def(
        "ze",
        Encoding::S16,
        1.0,
        0.0,
        Constraint::Number {
            min: -500.0,
            max: 500.0,
            step: None,
        },
    );
    assert_eq!(encode_write(&d, &json!(-300)).unwrap(), 65236); // 0xFEA4
    assert_eq!(encode_write(&d, &json!(300)).unwrap(), 300);
    // in-constraint value whose raw exceeds s16 rejects
    let wide = def(
        "wide",
        Encoding::S16,
        1.0,
        0.0,
        Constraint::Number {
            min: 0.0,
            max: 60000.0,
            step: None,
        },
    );
    assert!(matches!(
        encode_write(&wide, &json!(40000)),
        Err(WriteError::Invalid { ref reason, .. }) if reason.contains("outside")
    ));
}

#[test]
fn non_writable_and_multiword_rejected() {
    let mut d = def(
        "locked",
        Encoding::U16,
        1.0,
        0.0,
        Constraint::Number {
            min: 0.0,
            max: 100.0,
            step: None,
        },
    );
    d.writable = false;
    assert!(matches!(
        encode_write(&d, &json!(5)),
        Err(WriteError::NotWritable { .. })
    ));

    let u32d = def(
        "dbl",
        Encoding::U32 {
            base_word: solar_controller::map::BaseWord::Low,
        },
        1.0,
        0.0,
        Constraint::Number {
            min: 0.0,
            max: 100.0,
            step: None,
        },
    );
    assert!(matches!(
        encode_write(&u32d, &json!(5)),
        Err(WriteError::Invalid { ref reason, .. }) if reason.contains("u16/s16")
    ));
}

#[test]
fn real_map_numbers_and_options_roundtrip() {
    let map = load_from_str(EMBEDDED_MAP).unwrap();
    for c in &map.controls {
        match &c.constraint {
            Constraint::Number { min, max, .. } => {
                for v in [*min, *max] {
                    let raw =
                        encode_write(c, &json!(v)).unwrap_or_else(|e| panic!("{}: {e}", c.name));
                    match decode_field(&Field::from(c), &[raw]).unwrap() {
                        solar_controller::decode::Value::Number(back) => {
                            assert!(
                                (back - v).abs() < 1e-9,
                                "{}: {v} -> {raw} -> {back}",
                                c.name
                            );
                        }
                        other => panic!("{}: decoded to {other:?}", c.name),
                    }
                }
            }
            Constraint::Select { options } => {
                for o in options {
                    let raw = encode_write(c, &json!(o.value))
                        .unwrap_or_else(|e| panic!("{}: {e}", c.name));
                    assert_eq!(raw, o.value);
                    assert_eq!(
                        decode_field(&Field::from(c), &[raw]).unwrap(),
                        solar_controller::decode::Value::Text(o.label.clone())
                    );
                }
            }
            Constraint::Switch { on, off, bitmask } => match bitmask {
                None => {
                    assert_eq!(encode_write(c, &json!(true)).unwrap(), *on);
                    assert_eq!(encode_write(c, &json!(false)).unwrap(), *off);
                }
                Some(mask) => {
                    // Neighbouring flags must survive; only the mask moves.
                    let current = !*mask;
                    let on_raw = encode_write_masked(c, &json!(true), current).unwrap();
                    let off_raw = encode_write_masked(c, &json!(false), current).unwrap();
                    assert_eq!(on_raw & !*mask, current & !*mask);
                    assert_eq!(off_raw & !*mask, current & !*mask);
                    assert_eq!(on_raw & *mask, *on);
                    assert_eq!(off_raw & *mask, *off);
                    // A masked switch decodes to the masked raw value, which is
                    // the constraint's `on` code - not necessarily 1 (reg 228's
                    // beep is bits 2-3: on = 0x0C, off = 0x08).
                    assert_eq!(
                        decode_field(&Field::from(c), &[on_raw]).unwrap(),
                        solar_controller::decode::Value::Number(f64::from(*on))
                    );
                }
            },
            Constraint::Time => {
                let raw = encode_write(c, &json!("18:35")).unwrap();
                assert_eq!(raw, 1835, "{}", c.name);
                assert_eq!(
                    decode_field(&Field::from(c), &[raw]).unwrap(),
                    solar_controller::decode::Value::Text("18:35".into())
                );
            }
        }
    }
}
