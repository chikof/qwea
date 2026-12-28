//! The screen as the user sees it: events and keys go in, drawn rows come out.

use std::path::Path;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use qwea_agent::{Approval, Mode, SessionInfo, UiEvent};
use tokio::sync::oneshot;

use super::ask::{ARMED_PROMPT, ASK_PROMPT, Armed, Ask, COMMANDS, FILE_CHANGES};
use super::git::GitInfo;
use super::log::{self, Kind, Scroll};
use super::look::to_u16;
use super::screen::render;
use super::sessions::Picker;
use super::state::{ASK_GUARD, KeyAction, MAX_ROWS, State, WHEEL};
use ratatui::Terminal;
use ratatui::backend::TestBackend;

fn state() -> State {
    State::new("s", Mode::Code, "m", 200_000, Path::new("/tmp/proj"))
}

fn rows(s: &State, kind: Kind) -> Vec<&str> {
    s.log
        .rows
        .iter()
        .filter(|r| r.kind == kind)
        .map(|r| r.text.as_str())
        .collect()
}

fn press(c: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)
}

const ENTER: KeyEvent = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);

/// One open ask, drawn whole at the returned time, and its answer.
fn shown_ask(s: &mut State) -> (Instant, oneshot::Receiver<bool>) {
    let (reply, rx) = oneshot::channel();
    s.apply(UiEvent::Ask {
        worker: None,
        kind: COMMANDS.into(),
        what: "x".into(),
        reply,
    });
    let t0 = Instant::now();
    s.drawn(t0);
    s.ask_shown = true;
    s.ask_standing = true;
    (t0, rx)
}

/// Draw `s` and return the screen's rows.
fn screen(s: &mut State, w: u16, h: u16) -> Vec<String> {
    let mut t = Terminal::new(TestBackend::new(w, h)).expect("terminal");
    t.draw(|f| render(f, s)).expect("draw");
    let b = t.backend().buffer();
    (0..h)
        .map(|y| (0..w).map(|x| b[(x, y)].symbol()).collect())
        .collect()
}

#[test]
fn newest_and_oldest_text_stay_reachable_past_u16_lines() {
    let mut s = state();
    s.push(Kind::Info, "first");
    for _ in 0..800 {
        s.push(Kind::Answer, &"x".repeat(4000));
    }
    s.push(Kind::Info, "last");
    let rows = screen(&mut s, 40, 10);
    assert!(s.log.max_scroll > usize::from(u16::MAX));
    assert!(rows[7].starts_with("last"), "{rows:?}");
    assert!(rows[6].starts_with("xxx"), "{rows:?}");
    s.log.set_top(0);
    let rows = screen(&mut s, 40, 10);
    assert!(rows[0].starts_with("first"), "{rows:?}");
    assert!(rows[1].starts_with("xxx"), "{rows:?}");
}

#[test]
fn view_matches_the_whole_transcript_at_every_offset() {
    let mut s = state();
    for i in 0..12 {
        s.push(Kind::Answer, &format!("{i} {}", "word ".repeat(i * 3)));
    }
    s.push(Kind::Answer, "");
    s.push(Kind::Answer, "end");
    let live = log::Live {
        now: Instant::now(),
        waiting: false,
    };
    let lines = s.log.rows.iter().flat_map(|r| r.lines(20, live));
    let all: Vec<String> = lines.map(|l| format!("{:<20}", l.to_string())).collect();
    let total = all.len();
    for top in 0..=total - 6 {
        s.log.max_scroll = usize::MAX;
        s.log.set_top(top);
        assert_eq!(screen(&mut s, 20, 8)[..6], all[top..top + 6], "top {top}");
    }
}

#[test]
fn images_scroll_with_the_text_and_bad_ones_say_so() {
    let path = std::env::temp_dir().join(format!("qwea-tui-{}.png", std::process::id()));
    image::RgbImage::from_pixel(80, 64, image::Rgb([9, 8, 7]))
        .save(&path)
        .expect("save");
    let mut s = state();
    s.push(Kind::Info, "above");
    s.push_image(path.to_str().expect("utf8"));
    s.push(Kind::Info, "below");
    // 10 by 4 cells; the transcript has 4 lines: the last 3 of the image and `below`.
    let rows = screen(&mut s, 30, 6);
    assert_eq!(rows[0].trim_end(), "▀".repeat(10));
    assert_eq!(rows[2].trim_end(), "▀".repeat(10));
    assert_eq!(rows[3].trim_end(), "below");
    s.log.set_top(0);
    let rows = screen(&mut s, 30, 6);
    assert_eq!(rows[0].trim_end(), "above");
    assert_eq!(rows[1].trim_end(), "▀".repeat(10));
    assert_eq!(screen(&mut s, 5, 6)[1], "▀".repeat(5), "cut, not wrapped");
    std::fs::remove_file(&path).expect("cleanup");
    s.log.scroll = Scroll::Follow;
    s.push_image("/nonexistent.png");
    assert!(screen(&mut s, 80, 6)[3].contains("[image /nonexistent.png: No such file"));
}

#[test]
fn attached_images_are_counted_and_removable() {
    let mut s = state();
    let ctrl_v = KeyEvent::new(KeyCode::Char('v'), KeyModifiers::CONTROL);
    assert_eq!(s.key(ctrl_v, Instant::now()), KeyAction::Clipboard);
    s.attached = vec![vec![1], vec![2]];
    s.input.insert("x");
    s.fetching = 1;
    assert_eq!(s.key(ENTER, Instant::now()), KeyAction::None);
    assert!(screen(&mut s, 40, 6)[4].starts_with("› [reading image] x"));
    s.fetching = 0;
    assert!(screen(&mut s, 40, 6)[4].starts_with("› [2 images] x"));
    let back = KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE);
    s.key(back, Instant::now());
    assert_eq!(s.attached.len(), 2);
    s.key(back, Instant::now());
    assert!(screen(&mut s, 40, 6)[4].starts_with("› [1 image] "));
}

#[test]
fn streamed_text_regrows_its_row() {
    let mut s = state();
    s.apply(UiEvent::Text("a".into()));
    screen(&mut s, 10, 5);
    s.apply(UiEvent::Text("b".repeat(40).into()));
    s.apply(UiEvent::Text("Z".into()));
    let rows = screen(&mut s, 10, 5);
    assert!(rows[2].contains('Z'), "{rows:?}");
}

#[test]
fn dropped_rows_do_not_move_the_view() {
    let mut s = state();
    for i in 0..MAX_ROWS {
        s.push(Kind::Info, &format!("row {i}"));
    }
    screen(&mut s, 20, 6);
    s.log.set_top(50);
    assert!(screen(&mut s, 20, 6)[0].starts_with("row 50 "));
    for _ in 0..3 {
        s.push(Kind::Info, "new");
    }
    assert!(screen(&mut s, 20, 6)[0].starts_with("row 50 "));
}

#[test]
fn held_y_never_approves() {
    let mut s = state();
    let (t0, mut r1) = shown_ask(&mut s);
    for i in 0..50 {
        let at = t0 + ASK_GUARD + Duration::from_millis(30 * i);
        assert_eq!(s.key(press('y'), at), KeyAction::None);
    }
    assert!(r1.try_recv().is_err());
    assert_eq!(s.key(press('e'), t0 + ASK_GUARD), KeyAction::None);
    assert_eq!(r1.try_recv(), Ok(false));
    assert_eq!(s.ask_armed, Armed::No);
}

#[test]
fn enter_or_alt_y_alone_denies() {
    let alt_y = KeyEvent::new(KeyCode::Char('y'), KeyModifiers::ALT);
    for k in [ENTER, alt_y] {
        let mut s = state();
        let (t0, mut rx) = shown_ask(&mut s);
        s.key(k, t0 + ASK_GUARD);
        assert_eq!(rx.try_recv(), Ok(false));
    }
}

#[test]
fn esc_read_together_with_enter_denies_an_armed_ask() {
    let mut s = state();
    let (t0, mut rx) = shown_ask(&mut s);
    s.key(press('y'), t0 + ASK_GUARD);
    s.key(
        KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT),
        t0 + ASK_GUARD,
    );
    assert_eq!(rx.try_recv(), Ok(false));
}

#[test]
fn armed_ask_that_no_longer_fits_cannot_be_approved() {
    let mut s = state();
    let (t0, mut rx) = shown_ask(&mut s);
    s.key(press('y'), t0 + ASK_GUARD);
    s.ask_shown = false;
    s.key(ENTER, t0 + ASK_GUARD);
    assert!(rx.try_recv().is_err());
}

#[test]
fn popup_shows_what_the_next_key_does() {
    let mut s = state();
    let (t0, _rx) = shown_ask(&mut s);
    assert!(screen(&mut s, 60, 12).concat().contains(ASK_PROMPT));
    s.key(press('y'), t0 + ASK_GUARD);
    assert!(screen(&mut s, 60, 12).concat().contains(ARMED_PROMPT));
}

#[test]
fn text_appends_across_deltas_and_newlines() {
    let mut s = state();
    for t in ["he", "llo\nwor", "ld", "\n", "x"] {
        s.apply(UiEvent::Text(t.into()));
    }
    assert_eq!(rows(&s, Kind::Answer), ["hello", "world", "x"]);
}

#[test]
fn text_after_a_progress_line_starts_a_new_row() {
    let mut s = state();
    s.apply(UiEvent::Text("a".into()));
    s.apply(UiEvent::Line {
        worker: None,
        line: "● bash ls".into(),
    });
    s.apply(UiEvent::Text("b".into()));
    assert_eq!(rows(&s, Kind::Answer), ["a", "b"]);
    assert_eq!(rows(&s, Kind::Progress), ["● bash ls"]);
}

#[test]
fn control_characters_are_removed() {
    let mut s = state();
    s.apply(UiEvent::Text("a\x1b[2Jb\tc".into()));
    assert_eq!(rows(&s, Kind::Answer), ["a[2Jb c"]);
}

fn plain(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn worker(s: &mut State, n: u32, task: &str) {
    s.apply(UiEvent::WorkerStart {
        worker: n,
        title: task.into(),
        task: task.into(),
        model: "claude-haiku-4-5".into(),
        window: Some(200_000),
    });
    s.apply(UiEvent::WorkerRun { worker: n });
}

fn worker_step(s: &mut State, n: u32, name: &str, what: &str) {
    let event = Box::new(UiEvent::Step {
        id: "1".into(),
        name: name.into(),
        what: what.into(),
    });
    s.apply(UiEvent::Worker { worker: n, event });
}

#[test]
fn each_agent_has_a_card_and_a_log() {
    let mut s = state();
    s.begin_turn();
    worker(&mut s, 1, "fix it");
    worker(&mut s, 2, "write tests");
    worker_step(&mut s, 1, "edit", "src/a.rs");
    worker_step(&mut s, 2, "bash", "cargo test");
    s.apply(UiEvent::Usage {
        worker: Some(1),
        counts: qwea_agent::TokenCounts {
            input: 50_000,
            ..Default::default()
        },
    });
    let list = screen(&mut s, 90, 30).join("\n");
    assert!(list.contains("a1 fix it") && list.contains("Editing a.rs"));
    assert!(s.log.rows.is_empty(), "the conversation stays its own");

    let ctrl_o = KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL);
    s.key(ctrl_o, Instant::now());
    let map = screen(&mut s, 90, 30).join("\n");
    for text in [
        "Lead",
        "Waits for 2 agents",
        "Running cargo test",
        "25%",
        "┴",
    ] {
        assert!(map.contains(text), "{text} in\n{map}");
    }
    assert!(
        map.contains("Editing a.rs") && map.contains("Editing src/a.rs"),
        "{map}"
    );
    s.key(plain(KeyCode::Right), Instant::now());
    let map = screen(&mut s, 90, 30).join("\n");
    assert_eq!(map.matches("Running cargo test").count(), 2, "{map}");
    assert!(!map.contains("Editing src/a.rs"), "{map}");

    s.apply(UiEvent::WorkerEnd {
        worker: 2,
        ms: None,
        error: Some("no such model".into()),
    });
    s.apply(UiEvent::WorkerEnd {
        worker: 1,
        ms: Some(83_000),
        error: None,
    });
    assert_eq!(s.agents.running(), 0);
    let map = screen(&mut s, 90, 30).join("\n");
    assert!(map.contains("✗ a2") && map.contains("✓ a1"), "{map}");
    assert!(map.contains("1m 23s"), "{map}");
    assert!(map.contains("no such model"), "{map}");
    s.key(plain(KeyCode::Esc), Instant::now());
    assert!(!s.agents.open);
    s.begin_turn();
    assert!(s.agents.workers.is_empty());
}

#[test]
fn choosing_on_the_map_does_not_answer_a_question() {
    let mut s = state();
    worker(&mut s, 1, "one");
    worker(&mut s, 2, "two");
    s.agents.open = true;
    let mut rx = ask(&mut s, COMMANDS);
    let map = screen(&mut s, 90, 30).join("\n");
    assert!(map.contains("Ctrl-O closes") && !map.contains("Esc closes"));
    let t0 = Instant::now();
    s.drawn(t0);
    for code in [KeyCode::Right, KeyCode::Tab, KeyCode::Left] {
        s.key(plain(code), t0 + ASK_GUARD);
    }
    assert!(rx.try_recv().is_err(), "still open");
    assert_eq!(s.asks.len(), 1);
    s.key(plain(KeyCode::Esc), t0 + ASK_GUARD);
    assert_eq!(rx.try_recv(), Ok(false));
}

#[test]
fn a_failed_turn_and_the_log_being_read_stay_visible() {
    let mut s = state();
    worker(&mut s, 1, "one");
    worker(&mut s, 2, "two");
    s.agents.open = true;
    screen(&mut s, 90, 30);
    s.key(plain(KeyCode::PageUp), Instant::now());
    s.apply(UiEvent::WorkerEnd {
        worker: 1,
        ms: Some(1),
        error: None,
    });
    assert_eq!(s.agents.selected(), Some(0), "still the one being read");
    s.fail_running();
    assert!(!s.agents.open, "the transcript has the error");
    s.begin_turn();
    s.agents.click(5, 25);
    assert!(!s.agents.open, "no list there anymore");
}

#[test]
fn a_click_selects_an_agent() {
    let mut s = state();
    for n in 1..=9 {
        worker(&mut s, n, &format!("task {n}"));
    }
    let rows = screen(&mut s, 90, 40);
    let y = rows.iter().position(|r| r.contains("a2 task 2"));
    s.agents.click(5, to_u16(y.expect("row of a2")));
    assert!(s.agents.open);
    assert_eq!(s.agents.selected(), Some(1));
    // The selected one is always on screen.
    for i in 1..9 {
        assert_eq!(s.agents.selected(), Some(i));
        let map = screen(&mut s, 60, 24).join("\n");
        assert!(map.contains(&format!("a{} · ", i + 1)), "{i}\n{map}");
        s.key(plain(KeyCode::Right), Instant::now());
    }
}

#[test]
fn a_cancelled_turn_stops_running_agents_only() {
    let mut s = state();
    worker(&mut s, 1, "a");
    worker(&mut s, 2, "b");
    worker_step(&mut s, 1, "bash", "sleep 9");
    s.apply(UiEvent::WorkerEnd {
        worker: 2,
        ms: Some(1),
        error: None,
    });
    s.fail_running();
    assert_eq!(s.agents.running(), 0);
    let list = screen(&mut s, 80, 24).join("\n");
    assert!(list.contains("✗ a1") && list.contains("✓ a2"), "{list}");
}

#[test]
fn asks_are_answered_in_order() {
    let mut s = state();
    let (t1, mut r1) = oneshot::channel();
    let (t2, mut r2) = oneshot::channel();
    let (t3, mut r3) = oneshot::channel();
    for (worker, tx) in [(None, t1), (Some(3), t2), (None, t3)] {
        s.apply(UiEvent::Ask {
            worker,
            kind: COMMANDS.into(),
            what: "bash ls".into(),
            reply: tx,
        });
    }
    assert_eq!(s.asks.len(), 3);
    // Each ask is guarded from its own first draw.
    let first = Instant::now();
    s.drawn(first);
    let second = first + ASK_GUARD;
    s.ask_shown = true;
    assert_eq!(s.key(press('y'), second), KeyAction::None);
    assert_eq!(s.key(ENTER, second), KeyAction::None);
    assert_eq!(r1.try_recv(), Ok(true));
    // The next one is not on screen yet, however long the draw takes.
    assert_eq!(s.key(press('n'), second + ASK_GUARD), KeyAction::None);
    assert!(r2.try_recv().is_err());
    s.drawn(second);
    let third = second + ASK_GUARD;
    assert_eq!(s.key(press('x'), third), KeyAction::None);
    assert_eq!(r2.try_recv(), Ok(false));
    s.drawn(third);
    let end = third + ASK_GUARD;
    assert_eq!(
        s.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), end),
        KeyAction::None
    );
    assert_eq!(r3.try_recv(), Ok(false));
    // The answer keys did not reach the input.
    assert!(s.input.is_empty());
}

#[test]
fn ask_ignores_keys_until_the_guard_has_passed() {
    let mut s = state();
    let (t0, mut rx) = shown_ask(&mut s);
    let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
    for dt in [0, 100, 299] {
        let at = t0 + Duration::from_millis(dt);
        assert_eq!(s.key(press('y'), at), KeyAction::None);
        assert_eq!(s.key(esc, at), KeyAction::None);
    }
    // Dropped, not queued: the ask is still open and the input is untouched.
    assert_eq!(s.asks.len(), 1);
    assert!(rx.try_recv().is_err());
    assert!(s.input.is_empty());
    assert_eq!(s.key(press('y'), t0 + ASK_GUARD), KeyAction::None);
    assert_eq!(s.key(ENTER, t0 + ASK_GUARD), KeyAction::None);
    assert_eq!(rx.try_recv(), Ok(true));
    assert!(s.asks.is_empty());
}

#[test]
fn truncated_ask_cannot_be_approved() {
    let mut s = state();
    let (t0, mut rx) = shown_ask(&mut s);
    s.ask_shown = false;
    assert_eq!(s.key(press('y'), t0 + ASK_GUARD), KeyAction::None);
    assert_eq!(s.key(press('Y'), t0 + ASK_GUARD), KeyAction::None);
    assert_eq!(s.asks.len(), 1);
    assert!(rx.try_recv().is_err());
    assert_eq!(s.key(press('n'), t0 + ASK_GUARD), KeyAction::None);
    assert_eq!(rx.try_recv(), Ok(false));
    assert!(s.asks.is_empty());
    assert!(!s.ask_shown);
}

#[test]
fn marks_that_take_a_cell_cannot_push_text_off_the_screen() {
    let mut s = state();
    let (reply, _rx) = oneshot::channel();
    s.apply(UiEvent::Ask {
        worker: None,
        kind: COMMANDS.into(),
        what: format!("{}; END", "\u{ff71}\u{ff9e}".repeat(420)).into(),
        reply,
    });
    for _ in 0..60 {
        let shown = screen(&mut s, 80, 24).concat();
        if s.ask_shown {
            assert!(
                shown.contains("END") && shown.contains(ASK_PROMPT),
                "{shown}"
            );
            return;
        }
        s.ask_view.top += s.ask_view.page;
    }
    panic!("the end is never reached");
}

#[test]
fn a_long_ask_can_be_approved_once_all_of_it_was_on_screen() {
    let mut s = state();
    let (reply, mut rx) = oneshot::channel();
    // Each character once, so that wrapping cannot hide one.
    let what: String = ('\u{100}'..'\u{240}').collect();
    s.apply(UiEvent::Ask {
        worker: None,
        kind: COMMANDS.into(),
        what: what.as_str().into(),
        reply,
    });
    let key = |c| KeyEvent::new(c, KeyModifiers::NONE);
    let now = Instant::now() + ASK_GUARD;
    let mut all = screen(&mut s, 60, 6).concat();
    s.drawn(now.checked_sub(ASK_GUARD).expect("time"));
    assert!(!all.contains('\u{23f}') && !all.contains(ASK_PROMPT));
    // Neither `y` nor a skipped part approves.
    s.key(press('y'), now);
    s.key(ENTER, now);
    assert_eq!(s.ask_armed, Armed::No);
    s.ask_view.top = 1000;
    assert!(screen(&mut s, 60, 6).concat().contains('\u{23f}'));
    s.key(press('y'), now);
    assert_eq!(s.ask_armed, Armed::No);
    s.ask_view.top = 0;
    for _ in 0..40 {
        all += &screen(&mut s, 60, 6).concat();
        if s.ask_shown {
            break;
        }
        s.key(key(KeyCode::PageDown), now);
    }
    assert!(what.chars().all(|c| all.contains(c)));
    assert!(screen(&mut s, 60, 6).concat().contains(ASK_PROMPT));
    // Another width wraps anew, and so does what was seen.
    screen(&mut s, 50, 6);
    s.key(press('y'), now);
    assert_eq!(s.ask_armed, Armed::No);
    for _ in 0..80 {
        s.key(key(KeyCode::Down), now);
        screen(&mut s, 50, 6);
    }
    s.key(press('y'), now);
    s.key(ENTER, now);
    assert_eq!(rx.try_recv(), Ok(true));
}

#[test]
fn a_long_question_can_be_approved_at_every_height() {
    for pane in [false, true] {
        for h in 9..=40 {
            let mut s = state();
            if pane {
                worker(&mut s, 1, "task");
            }
            let _rx = ask(&mut s, COMMANDS);
            s.asks[0].what = "run: ".to_owned() + &"0123456789".repeat(230) + "END";
            let (mut end, mut now) = (false, Instant::now());
            for _ in 0..80 {
                let rows = screen(&mut s, 80, h).concat();
                end |= rows.contains("END");
                assert!(rows.contains("n Deny"), "height {h}: {rows}");
                if s.ask_shown {
                    break;
                }
                s.drawn(now);
                now += ASK_GUARD;
                s.key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE), now);
            }
            assert!(s.ask_shown && end, "height {h}, pane {pane}");
        }
    }
}

#[test]
fn deny_stays_visible_on_a_narrow_screen() {
    let mut s = state();
    let _rx = ask(&mut s, "a_very_long_server_name_and_its_tool");
    assert!(screen(&mut s, 32, 24).concat().contains("n Deny"));
}

#[test]
fn a_turn_reads_as_a_trail() {
    let mut s = state();
    s.push(Kind::Prompt, "fix it");
    s.apply(UiEvent::Thinking);
    s.apply(UiEvent::Step {
        id: "1".into(),
        name: "edit".into(),
        what: "a.rs".into(),
    });
    let rows = screen(&mut s, 80, 24);
    assert!(rows[1].starts_with("▎ fix it"), "{rows:?}");
    assert!(rows[4].contains("✓ Thought"), "{rows:?}");
    assert!(rows[5].contains("Editing a.rs"), "{rows:?}");
    s.apply(UiEvent::StepEnd {
        id: "1".into(),
        is_error: false,
        ms: Some(1500),
        note: "+1 -0".into(),
        detail: [qwea_agent::Detail {
            kind: qwea_agent::DetailKind::Added,
            text: "let x = 1;".into(),
        }]
        .into(),
    });
    s.apply(UiEvent::Text(
        "Done: **one** line.\n\n```rust\n# x\n```\n# End".into(),
    ));
    let rows = screen(&mut s, 80, 24);
    assert!(rows[5].trim_end().ends_with("+1 -0  1.5s"), "{rows:?}");
    assert!(rows[6].starts_with(" │   + let x = 1;"), "{rows:?}");
    assert_eq!(rows[8].trim_end(), "   Done: one line.");
    assert_eq!(rows[11].trim_end(), "    # x", "no heading inside code");
    assert_eq!(rows[13].trim_end(), "   End");
}

#[test]
fn a_stopped_turn_stops_its_steps() {
    let mut s = state();
    s.apply(UiEvent::Step {
        id: "1".into(),
        name: "bash".into(),
        what: "sleep 9".into(),
    });
    s.fail_running();
    let rows = screen(&mut s, 80, 24).concat();
    assert!(rows.contains("✗ Run sleep 9") && rows.contains("stopped"));
}

#[test]
fn tables_line_up_while_they_stream_in() {
    let mut s = state();
    for t in [
        "| a | b |\n|--",
        "-|---|\n| long",
        " cell | x |\nafter | bar",
    ] {
        s.apply(UiEvent::Text(t.into()));
    }
    let rows = screen(&mut s, 80, 24);
    assert_eq!(rows[0].trim_end(), "   a         │ b");
    assert_eq!(rows[1].trim_end(), "   ──────────┼──");
    assert_eq!(rows[2].trim_end(), "   long cell │ x");
    assert_eq!(rows[3].trim_end(), "   after | bar");
}

#[test]
fn the_input_grows_and_keeps_its_end() {
    let mut s = state();
    let rows = screen(&mut s, 40, 20);
    assert!(rows[17].contains("› Ask anything"), "{rows:?}");
    s.input.set("word ".repeat(80) + "END");
    let rows = screen(&mut s, 40, 20);
    assert!(rows[17].contains("END"), "{rows:?}");
    assert!(rows[12].contains("word") && !rows[11].contains("word"));
}

#[test]
fn the_cursor_is_drawn_where_it_is() {
    for (w, h) in [(40, 20), (40, 8)] {
        let mut s = state();
        s.paste("one\ntwo");
        s.key(plain(KeyCode::Left), Instant::now());
        let mut t = Terminal::new(TestBackend::new(w, h)).expect("terminal");
        t.draw(|f| render(f, &mut s)).expect("draw");
        let at = t.get_cursor_position().expect("cursor");
        assert_eq!(t.backend().buffer()[at].symbol(), "o", "{w}x{h}");
    }
}

#[test]
fn sent_messages_come_back_also_commands() {
    let mut s = state();
    let now = Instant::now();
    s.apply(UiEvent::Prompt("of before".into()));
    screen(&mut s, 80, 24);
    for line in ["/usage", "second"] {
        s.input.set(line);
        assert_eq!(s.key(ENTER, now), KeyAction::Submit(line.into()));
    }
    for text in ["second", "/usage", "of before", "of before"] {
        s.key(plain(KeyCode::Up), now);
        assert_eq!(s.input.text(), text);
    }
    for text in ["/usage", "second", ""] {
        s.key(plain(KeyCode::Down), now);
        assert_eq!(s.input.text(), text);
    }
}

#[test]
fn the_list_of_sessions_takes_all_keys() {
    let mut s = state();
    let now = Instant::now();
    let info = SessionInfo {
        id: "00000000000000aa".into(),
        title: "older one".into(),
        model: "m".into(),
        cwd: None,
        modified: std::time::SystemTime::now(),
    };
    let open = || Some(Picker::new(vec![info.clone()], Path::new("/w"), "", None));
    s.picker = open();
    s.paste("no\nsuch");
    assert!(screen(&mut s, 80, 12).concat().contains("0 in all"));
    s.picker = open();
    s.key(press('o'), now);
    assert!(screen(&mut s, 80, 12).concat().contains("› older one"));
    assert!(s.input.is_empty());
    assert_eq!(s.key(ENTER, now), KeyAction::Resume(info.clone()));
    let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
    assert_eq!(s.key(ctrl_c, now), KeyAction::Closed);
    assert!(s.picker.is_none());
}

#[test]
fn closed_asks_are_dropped() {
    let mut s = state();
    let (tx1, rx1) = oneshot::channel();
    let (tx2, mut rx2) = oneshot::channel();
    for tx in [tx1, tx2] {
        s.apply(UiEvent::Ask {
            worker: None,
            kind: COMMANDS.into(),
            what: "x".into(),
            reply: tx,
        });
    }
    let t0 = Instant::now();
    s.drawn(t0);
    s.ask_shown = true;
    s.key(press('y'), t0 + ASK_GUARD);
    assert_eq!(s.ask_armed, Armed::Once);
    drop(rx1);
    // The dead front ask goes, and the live one behind it starts unarmed, with its own
    // guard window.
    let t1 = t0 + Duration::from_secs(1);
    assert_eq!(s.key(ENTER, t1), KeyAction::None);
    assert_eq!(s.asks.len(), 1);
    assert!(rx2.try_recv().is_err());
    s.drawn(t1);
    s.ask_shown = true;
    s.key(press('y'), t1 + ASK_GUARD);
    s.key(ENTER, t1 + ASK_GUARD);
    assert_eq!(rx2.try_recv(), Ok(true));
    // With every ask dead, a key goes to the input again.
    let (tx, rx) = oneshot::channel();
    s.apply(UiEvent::Ask {
        worker: None,
        kind: COMMANDS.into(),
        what: "x".into(),
        reply: tx,
    });
    drop(rx);
    s.key(press('a'), t1 + ASK_GUARD);
    assert!(s.asks.is_empty());
    assert_eq!(s.input.text(), "a");
}

#[test]
fn paste_is_clean_and_ignored_during_an_ask() {
    let mut s = state();
    s.paste("a\r\nb\nc\x1b[2J\td");
    assert_eq!(s.input.text(), "a\nb\nc[2J    d");
    let (tx, _rx) = oneshot::channel();
    s.apply(UiEvent::Ask {
        worker: None,
        kind: COMMANDS.into(),
        what: "x".into(),
        reply: tx,
    });
    s.paste("zzz");
    assert_eq!(s.input.text(), "a\nb\nc[2J    d");
}

#[test]
fn transcript_drops_oldest_rows() {
    let mut s = state();
    for i in 0..MAX_ROWS + 5 {
        s.push(Kind::Info, &i.to_string());
    }
    assert_eq!(s.log.rows.len(), MAX_ROWS);
    assert_eq!(s.log.rows.front().map(|r| r.text.as_str()), Some("5"));
}

#[test]
fn dropped_asks_deny() {
    let mut s = state();
    let (tx, mut rx) = oneshot::channel();
    s.apply(UiEvent::Ask {
        worker: None,
        kind: COMMANDS.into(),
        what: "x".into(),
        reply: tx,
    });
    s.asks.clear();
    assert_eq!(rx.try_recv(), Err(oneshot::error::TryRecvError::Closed));
}

#[test]
fn input_keys() {
    let mut s = state();
    let now = Instant::now();
    for c in "hi".chars() {
        s.key(press(c), now);
    }
    s.key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE), now);
    assert_eq!(s.input.text(), "h");
    assert_eq!(
        s.key(
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL),
            now
        ),
        KeyAction::None
    );
    assert_eq!(
        s.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), now),
        KeyAction::Submit("h".into())
    );
    assert_eq!(
        s.key(
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL),
            now
        ),
        KeyAction::Exit
    );
    assert_eq!(
        s.key(
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            now
        ),
        KeyAction::Interrupt
    );
    // While a turn runs, Enter tells it; commands wait in the input line.
    s.running = true;
    s.input.insert("z");
    assert_eq!(s.key(ENTER, now), KeyAction::Tell("z".into()));
    assert!(screen(&mut s, 40, 6)[4].starts_with("› [1 waiting] "));
    s.apply(UiEvent::Prompt("z".into()));
    assert_eq!(s.waiting, 0);
    s.input.insert("/undo");
    assert_eq!(s.key(ENTER, now), KeyAction::None);
    assert_eq!(s.input.text(), "/undo");
}

fn ask(s: &mut State, kind: &str) -> oneshot::Receiver<bool> {
    let (reply, rx) = oneshot::channel();
    s.apply(UiEvent::Ask {
        worker: None,
        kind: kind.into(),
        what: "x".into(),
        reply,
    });
    rx
}

#[test]
fn a_kind_can_be_allowed_for_the_session() {
    let mut s = state();
    let (t0, mut first) = shown_ask(&mut s);
    let mut queued = ask(&mut s, COMMANDS);
    let mut other = ask(&mut s, "my_tool");
    assert!(
        screen(&mut s, 80, 12)
            .concat()
            .contains("a This session   (commands+files+web)")
    );
    let at = t0 + ASK_GUARD;
    // `a` alone does nothing, and another key still denies.
    s.key(press('a'), at);
    assert!(first.try_recv().is_err() && queued.try_recv().is_err());
    s.key(ENTER, at);
    assert_eq!((first.try_recv(), queued.try_recv()), (Ok(true), Ok(true)));
    assert!(other.try_recv().is_err());
    assert_eq!(s.asks.len(), 1);
    assert_eq!(ask(&mut s, COMMANDS).try_recv(), Ok(true));
    assert_eq!(ask(&mut s, FILE_CHANGES).try_recv(), Ok(true));
    assert_eq!(ask(&mut s, "web pages of docs.rs").try_recv(), Ok(true));
    s.approvals("reset");
    assert!(ask(&mut s, COMMANDS).try_recv().is_err());
    s.approvals("all");
    assert_eq!(other.try_recv(), Ok(true));
    assert!(s.asks.is_empty());
}

#[test]
fn a_kind_can_be_allowed_for_the_project() {
    use crate::saved_approvals::test::{dir, trusted};
    let dir = dir("tui");
    let project = || trusted(&dir, "/p");
    let mut s = state();
    s.remember(project());
    let (t0, mut first) = shown_ask(&mut s);
    let mut queued = ask(&mut s, FILE_CHANGES);
    let at = t0 + ASK_GUARD;
    assert!(screen(&mut s, 80, 12).concat().contains("p This project"));
    s.key(press('p'), at);
    assert!(first.try_recv().is_err());
    let armed = "Always allow in this project: commands+files+web";
    assert!(screen(&mut s, 80, 12).concat().contains(armed));
    s.key(ENTER, at);
    assert_eq!((first.try_recv(), queued.try_recv()), (Ok(true), Ok(true)));

    let mut later = state();
    later.remember(project());
    assert!(rows(&later, Kind::Info)[0].starts_with("allowed in this project: commands"));
    assert_eq!(ask(&mut later, COMMANDS).try_recv(), Ok(true));
    assert!(ask(&mut later, "my_tool").try_recv().is_err());
    let mut other = state();
    other.remember(trusted(&dir, "/q"));
    assert!(ask(&mut other, COMMANDS).try_recv().is_err());

    later.approvals("reset");
    let mut last = state();
    last.remember(project());
    assert!(ask(&mut last, COMMANDS).try_recv().is_err());
    std::fs::remove_dir_all(&dir).expect("cleanup");
}

#[test]
fn p_does_nothing_where_it_is_not_offered() {
    let mut s = state();
    let (t0, mut rx) = shown_ask(&mut s);
    assert!(!screen(&mut s, 80, 12).concat().contains("This project"));
    s.key(press('p'), t0 + ASK_GUARD);
    s.key(press('y'), t0 + ASK_GUARD);
    s.key(press('p'), t0 + ASK_GUARD);
    assert_eq!((s.ask_armed, rx.try_recv().is_err()), (Armed::Once, true));
    // Too low to say what would be allowed.
    let mut s = state();
    let (t0, _rx) = shown_ask(&mut s);
    screen(&mut s, 60, 5);
    s.key(press('a'), t0 + ASK_GUARD);
    assert_eq!(s.ask_armed, Armed::No);
}

#[test]
fn what_would_be_allowed_is_never_cut() {
    let kind = format!("server_{}", "tool".repeat(14));
    for w in [30, 45, 60, 80] {
        let mut s = state();
        let _rx = ask(&mut s, &kind);
        let t0 = Instant::now();
        for (key, h) in [(None, 24), (Some('a'), 24), (None, 12)] {
            let whole = screen(&mut s, w, h).concat().replace(['▎', ' '], "");
            assert!(whole.contains(&kind), "{w}x{h}: {whole}");
            s.drawn(t0);
            if let Some(k) = key {
                s.key(press(k), t0 + ASK_GUARD);
                assert_eq!(s.ask_armed, Armed::Session);
            }
        }
    }
}

#[test]
fn approvals_say_what_the_flags_decide() {
    let mut s = state();
    s.approval = Approval::Yes;
    s.approvals("reset");
    s.approval = Approval::ReadOnly;
    s.approvals("all");
    assert!(!s.grants.all);
    let shown = rows(&s, Kind::Info);
    assert!(shown[0].contains("--yes") && shown[1].contains("--read-only"));
}

#[test]
fn the_task_list_stays_while_it_is_followed() {
    use qwea_agent::{Task, TaskStatus};
    let list = |done: usize| {
        let task = |i: usize| Task {
            text: format!("step{i}").into(),
            status: match i.cmp(&done) {
                std::cmp::Ordering::Less => TaskStatus::Completed,
                std::cmp::Ordering::Equal => TaskStatus::InProgress,
                std::cmp::Ordering::Greater => TaskStatus::Pending,
            },
        };
        UiEvent::Tasks((0..8).map(task).collect())
    };
    let mut s = state();
    s.apply(list(3));
    let all = screen(&mut s, 40, 30).concat();
    assert!(all.contains("Tasks  3 of 8") && all.contains("✓ step2") && all.contains("▸ step3"));
    assert!(!all.contains("step1") && all.contains("· step6") && !all.contains("step7"));
    s.apply(list(7));
    assert!(screen(&mut s, 40, 30).concat().contains("▸ step7"));
    // One line on a low screen, none for a finished or a forgotten list.
    let low = screen(&mut s, 40, 8).concat();
    assert!(low.contains("Tasks") && !low.contains("step7"));
    let question = ask(&mut s, COMMANDS);
    assert!(!screen(&mut s, 40, 30).concat().contains("Tasks"));
    drop(question);
    s.sync_asks();
    s.tasks.turn_begins();
    assert!(screen(&mut s, 40, 30).concat().contains("step7"));
    s.tasks.turn_begins();
    assert!(!screen(&mut s, 40, 30).concat().contains("Tasks"));
    s.apply(list(8));
    assert!(!screen(&mut s, 40, 30).concat().contains("Tasks"));
}

#[test]
fn a_message_to_go_back_to_is_chosen() {
    use super::rewind::Rewind;
    let prompt = |text: &str, resumed| qwea_agent::PastPrompt {
        text: text.into(),
        resumed,
    };
    let list = || {
        let all = vec![prompt("fir\x1bst\nline", true), prompt("second", false)];
        Some(Rewind::new(all))
    };
    let mut s = state();
    let now = Instant::now();
    s.rewind = list();
    let shown = screen(&mut s, 90, 12).concat();
    assert!(shown.contains("› second") && shown.contains("first line"));
    assert!(shown.contains("files only since the resume"));
    s.paste("not for the input");
    s.key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), now);
    assert_eq!(s.key(ENTER, now), KeyAction::Rewind(0));
    assert!(s.rewind.is_none() && s.input.is_empty());
    s.rewind = list();
    let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
    assert_eq!(s.key(esc, now), KeyAction::Closed);
    s.rewind = list();
    for (w, h) in (1..60).flat_map(|w| (1..9).map(move |h| (w, h))) {
        screen(&mut s, w, h);
    }
}

#[test]
fn a_paste_resets_the_choice_in_the_menu() {
    let mut s = state();
    let now = Instant::now();
    s.key(press('/'), now);
    s.key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), now);
    s.paste("approvals");
    assert_eq!(s.key(ENTER, now), KeyAction::Local("/approvals".into()));
}

#[test]
fn wheel_momentum_does_not_read_a_question() {
    let mut s = state();
    let _rx = ask(&mut s, COMMANDS);
    s.asks[0].what = "word ".repeat(200);
    screen(&mut s, 60, 8);
    let t0 = Instant::now();
    s.drawn(t0);
    s.wheel(false, t0);
    assert_eq!(s.ask_view.top, 0);
    s.wheel(false, t0 + ASK_GUARD);
    assert_eq!(s.ask_view.top, WHEEL);
}

#[test]
fn allowing_files_or_a_site_allows_nothing_else() {
    let mut s = state();
    s.grants.kinds.insert(FILE_CHANGES.into());
    s.grants.kinds.insert("web pages of docs.rs".into());
    assert_eq!(ask(&mut s, FILE_CHANGES).try_recv(), Ok(true));
    assert_eq!(ask(&mut s, "web pages of docs.rs").try_recv(), Ok(true));
    assert!(
        ask(&mut s, "web pages of docs.rs.evil.com")
            .try_recv()
            .is_err()
    );
    assert!(ask(&mut s, COMMANDS).try_recv().is_err());
}

#[test]
fn a_after_y_and_then_no_allows_nothing() {
    let mut s = state();
    let (t0, mut rx) = shown_ask(&mut s);
    s.key(press('a'), t0 + ASK_GUARD);
    s.key(press('n'), t0 + ASK_GUARD);
    assert_eq!(rx.try_recv(), Ok(false));
    assert!(s.grants.kinds.is_empty());
}

#[test]
fn the_wheel_scrolls_also_behind_a_short_question() {
    let mut s = state();
    for i in 0..50 {
        s.push(Kind::Info, &format!("row {i}"));
    }
    screen(&mut s, 40, 12);
    let bottom = s.log.top();
    s.wheel(true, Instant::now());
    assert_eq!(s.log.top(), bottom - 3);
    let _rx = shown_ask(&mut s);
    screen(&mut s, 40, 12);
    s.wheel(true, Instant::now());
    assert_eq!(s.log.top(), bottom - 6);
    s.wheel(false, Instant::now());
    s.wheel(false, Instant::now());
    // The question took some lines of the transcript.
    s.wheel(false, Instant::now());
    assert_eq!(s.log.scroll, Scroll::Follow);
}

#[test]
fn the_menu_finds_and_runs_commands() {
    let mut s = state();
    let now = Instant::now();
    let key = |c| KeyEvent::new(c, KeyModifiers::NONE);
    s.key(press('/'), now);
    let rows = screen(&mut s, 80, 14).concat();
    assert!(rows.contains("/compact") && rows.contains("/approvals"));
    s.key(press('u'), now);
    // Two commands match: Enter fills one in, and only the next Enter runs it.
    assert_eq!(s.key(ENTER, now), KeyAction::None);
    assert_eq!(s.input.text(), "/undo");
    assert_eq!(s.key(ENTER, now), KeyAction::Submit("/undo".into()));
    for c in "/mo".chars() {
        s.key(press(c), now);
    }
    s.key(key(KeyCode::Down), now);
    assert_eq!(s.key(ENTER, now), KeyAction::Submit("/mode code".into()));
    s.models = vec![("/model qwen".into(), "qwen4 at home".into())];
    for c in "/model".chars() {
        s.key(press(c), now);
    }
    assert!(screen(&mut s, 80, 14).concat().contains("qwen4 at home"));
    s.key(key(KeyCode::Down), now);
    assert_eq!(s.key(ENTER, now), KeyAction::Submit("/model qwen".into()));
    for c in "/etc/hosts".chars() {
        s.key(press(c), now);
    }
    assert!(!screen(&mut s, 80, 14).concat().contains("/exit"));
    s.input.clear();
    s.key(press('/'), now);
    s.key(key(KeyCode::Esc), now);
    assert!(!screen(&mut s, 80, 14).concat().contains("/exit"));
    s.running = true;
    for line in ["/approvals all", "/feedback it read\ntwice"] {
        s.input.set(line);
        assert_eq!(s.key(ENTER, now), KeyAction::Local(line.into()));
    }
    s.input.set("/feedbacks");
    assert_eq!(s.key(ENTER, now), KeyAction::None);
}

#[test]
fn scroll_keys() {
    let mut s = state();
    let now = Instant::now();
    s.log.max_scroll = 100;
    s.log.view_height = 11;
    let k = |code| KeyEvent::new(code, KeyModifiers::NONE);
    s.key(k(KeyCode::PageUp), now);
    assert_eq!(s.log.scroll, Scroll::Top(90));
    s.key(k(KeyCode::Home), now);
    assert_eq!(s.log.scroll, Scroll::Top(0));
    s.key(k(KeyCode::PageDown), now);
    assert_eq!(s.log.scroll, Scroll::Top(10));
    s.key(k(KeyCode::End), now);
    assert_eq!(s.log.scroll, Scroll::Follow);
    s.log.set_top(95);
    s.key(k(KeyCode::PageDown), now);
    assert_eq!(s.log.scroll, Scroll::Follow);
    // A transcript that fits never leaves follow mode.
    s.log.max_scroll = 0;
    s.key(k(KeyCode::Home), now);
    assert_eq!(s.log.scroll, Scroll::Follow);
}

#[test]
fn only_main_agent_usage_moves_the_bar() {
    let mut s = state();
    let counts = qwea_agent::TokenCounts {
        input: 1000,
        cache_read: 500,
        output: 100,
        ..Default::default()
    };
    s.apply(UiEvent::Usage {
        worker: Some(1),
        counts,
    });
    assert_eq!(s.last_prompt_tokens, 0);
    s.apply(UiEvent::Usage {
        worker: None,
        counts,
    });
    assert_eq!(s.last_prompt_tokens, 1600);
    assert_eq!(s.status_ctx().context_pct(), 0);
}

#[test]
fn render_survives_every_small_size() {
    for (h, map) in (1..=30).flat_map(|h| [(h, false), (h, true)]) {
        for w in 0..=60 {
            let mut s = state();
            s.push(Kind::Answer, "hello world, this is a long enough answer");
            worker(&mut s, 1, "first task");
            worker(&mut s, 2, "second task");
            worker_step(&mut s, 2, "bash", "make");
            s.agents.open = map;
            s.git = Some(GitInfo {
                branch: "main".to_owned(),
                untracked: 1,
                modified: 2,
            });
            let (reply, _rx) = oneshot::channel();
            s.asks.push_back(Ask {
                worker: Some(1),
                kind: COMMANDS.to_owned(),
                what: "rm -rf /tmp/some/where".to_owned(),
                reply,
            });
            let mut terminal = Terminal::new(TestBackend::new(w, h)).expect("terminal");
            terminal.draw(|f| render(f, &mut s)).expect("draw");
        }
    }
}

#[test]
fn title_is_the_first_prompt_only() {
    let mut s = state();
    s.set_title("fix\tthe bug");
    s.set_title("other");
    assert_eq!(s.title.as_deref(), Some("fix the bug"));
}
