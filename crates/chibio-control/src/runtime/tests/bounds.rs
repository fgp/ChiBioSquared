//! The bounds of a script's keys and pending items (proposal 4.2, 8):
//! load errors for declared keys, script errors at the call or the run's
//! commit for the rest.

use super::*;
use chibio_api::limits::{MAX_KEY_BYTES, MAX_KEYS_PER_SCRIPT, MAX_META_TEXT, MAX_PENDING_PER_SCRIPT, MAX_VALUE_BYTES};

fn load_error(src: &str) -> String {
    let h = harness();
    match h.load(&[("s", src)]) {
        Err(e) => e.to_string(),
        Ok(_) => panic!("loaded: {src}"),
    }
}

/// One more one-shot than `MAX_PENDING_PER_SCRIPT` is a script error of
/// the run that schedules it; as many as allowed are fine.
#[test]
fn pending_one_shots_are_bounded() {
    let src = |n: usize| {
        format!(
            r#"on(every(60.0), "t"); state.n = 0;
               fn t(info) {{ for i in 0..{n} {{ on(after(1000.0), "x"); }} }}
               fn x(info) {{ state.n += 1; }}"#
        )
    };
    let h = harness();
    h.run(&[("s", &src(MAX_PENDING_PER_SCRIPT))]);
    assert!(h.errors("s").is_empty(), "{:?}", h.errors("s"));
    let h = harness();
    h.run(&[("s", &src(MAX_PENDING_PER_SCRIPT + 1))]);
    let e = h.errors("s");
    assert_eq!(e.len(), 1, "{e:?}");
    assert!(e[0].contains(&format!("more than {MAX_PENDING_PER_SCRIPT}")), "{e:?}");
    assert!(h.status("s").timers.iter().all(|t| t.handler != "x"), "the failed run scheduled nothing");
}

/// Queued events count too: the emit that would exceed the bound for a
/// subscriber fails the emitting run.
#[test]
fn queued_events_are_bounded() {
    let h = harness();
    h.run(&[
        // The subscriber first: events for an inactive script are dropped.
        ("sub", r#"on(event("src.e"), "h"); fn h(info) {}"#),
        ("src", r#"declare_event("e"); on(every(60.0), "t");
                    fn t(info) { for i in 0..60 { emit_after(1000.0, "e"); } }"#),
    ]);
    assert!(h.errors("src").is_empty(), "{:?}", h.errors("src"));
    h.adv(60.0);
    let e = h.errors("src");
    assert_eq!(e.len(), 1, "{e:?}");
    assert!(e[0].contains("pending for the script sub"), "{e:?}");
}

#[test]
fn too_many_keys_are_a_load_error() {
    let fields = |n: usize| (0..n).map(|i| format!("state.f{i} = 0;")).collect::<Vec<_>>().join("\n");
    let h = harness();
    h.load(&[("s", &fields(MAX_KEYS_PER_SCRIPT))]).unwrap();
    let e = load_error(&fields(MAX_KEYS_PER_SCRIPT + 1));
    assert!(e.contains(&format!("at most {MAX_KEYS_PER_SCRIPT}")), "{e}");
}

#[test]
fn long_keys_are_refused() {
    // A declared variable (`var/s.<name>`): names are short anyway.
    let name = "v".repeat(MAX_KEY_BYTES - "var/s.".len() + 1);
    let e = load_error(&format!(r#"export("{name}", #{{ default: 0 }});"#));
    assert!(e.contains("names must match"), "{e}");
    // A field: `script/s/<field>`.
    let field = "f".repeat(MAX_KEY_BYTES - "script/s/".len() + 1);
    let e = load_error(&format!("state.{field} = 0;"));
    assert!(e.contains("key"), "{e}");
    // An `every` timer: `run/timer/s/<handler>`.
    let handler = "h".repeat(MAX_KEY_BYTES - "run/timer/s/".len() + 1);
    let e = load_error(&format!(r#"on(every(60.0), "{handler}"); fn {handler}(info) {{}}"#));
    assert!(e.contains("key"), "{e}");
    // A dynamic one-shot's last run (`run/last_run/s/<handler>`): an error
    // at the call.
    let handler = "h".repeat(MAX_KEY_BYTES - "run/last_run/s/".len() + 1);
    let h = harness();
    h.run(&[("s", &format!(r#"on(every(60.0), "t"); fn t(info) {{ on(after(1.0), "{handler}"); }} fn {handler}(info) {{}}"#))]);
    let e = h.errors("s");
    assert_eq!(e.len(), 1, "{e:?}");
    assert!(e[0].contains("key"), "{e:?}");
}

#[test]
fn long_metadata_texts_are_a_load_error() {
    let d = "d".repeat(MAX_META_TEXT + 1);
    let e = load_error(&format!(r#"export("x", #{{ default: 0, description: "{d}" }});"#));
    assert!(e.contains("metadata") || e.contains("bytes"), "{e}");
}

/// A value over `MAX_VALUE_BYTES`: a load error for a default, a script
/// error where a run writes it.
#[test]
fn large_values_are_refused() {
    let big = MAX_VALUE_BYTES; // a string of this many bytes encodes larger
    let e = load_error(&format!(r#"state.s = "{}";"#, "x".repeat(big)));
    assert!(e.contains("bytes"), "{e}");
    let h = harness();
    h.run(&[(
        "s",
        &format!(
            r#"export("out", #{{ default: "" }}); state.s = ""; state.ok = 0;
               on(every(60.0), "a"); on(every(60.0), "b"); on(every(60.0), "c");
               fn a(info) {{ state.s = "{x}"; }}
               fn b(info) {{ s.out = "{x}"; }}
               fn c(info) {{ state.ok += 1; }}"#,
            x = "x".repeat(big)
        ),
    )]);
    let e = h.errors("s");
    assert_eq!(e.len(), 2, "{e:?}");
    assert!(e.iter().all(|m| m.contains("bytes")), "{e:?}");
    assert_eq!(h.state("s")["s"], "");
    assert_eq!(h.state("s")["ok"], 1);
}
