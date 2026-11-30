//! Headless screenshots of every major screen, rendered through wgpu.
//!
//! Run with:
//! `PIGPAL_SNAPSHOT_DIR=/tmp/shots PIGPAL_SNAPSHOT_DATA=/path/to/copy cargo test --release snapshots -- --ignored --nocapture`
//!
//! `PIGPAL_SNAPSHOT_DATA` must point at a *copy* of a data directory; the
//! harness copies it again into a temporary folder so originals are never touched.
use super::*;
use egui_kittest::Harness;
use std::path::Path;

fn copy_dir(from: &Path, to: &Path) {
    for entry in walkdir::WalkDir::new(from)
        .into_iter()
        .filter_map(|e| e.ok())
    {
        let target = to.join(entry.path().strip_prefix(from).unwrap());
        if entry.file_type().is_dir() {
            std::fs::create_dir_all(&target).unwrap();
        } else {
            std::fs::copy(entry.path(), &target).unwrap();
        }
    }
}

fn harness(root: Root, size: Vec2) -> Harness<'static, Desktop> {
    Harness::builder()
        .wgpu()
        .with_size(size)
        .with_pixels_per_point(2.0)
        .with_max_steps(8)
        .build_eframe(move |cc| Desktop::new(cc, root))
}

fn shoot(h: &mut Harness<'_, Desktop>, dir: &Path, name: &str) {
    for _ in 0..4 {
        h.step();
    }
    let image = h.render().expect("render");
    image.save(dir.join(format!("{name}.png"))).unwrap();
    println!("saved {name}");
}

fn settle(h: &mut Harness<'_, Desktop>, until: impl Fn(&Desktop) -> bool) {
    for _ in 0..400 {
        h.step();
        if until(h.state()) {
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[test]
#[ignore = "writes PNG screenshots; run explicitly"]
fn snapshots() {
    let out = PathBuf::from(std::env::var("PIGPAL_SNAPSHOT_DIR").expect("PIGPAL_SNAPSHOT_DIR"));
    std::fs::create_dir_all(&out).unwrap();
    let temp = tempfile::tempdir().unwrap();
    if let Ok(data) = std::env::var("PIGPAL_SNAPSHOT_DATA") {
        copy_dir(Path::new(&data), temp.path());
    }
    let size = Vec2::new(1280.0, 820.0);
    let root = Root::open(temp.path().to_path_buf()).unwrap();
    let mut h = harness(root, size);
    shoot(&mut h, &out, "01_new_session");

    // Saved session review: prefer the richest real capture.
    let pick = {
        let d = h.state();
        d.sessions
            .iter()
            .find(|s| s.subject == "pig 6")
            .or_else(|| d.sessions.first())
            .map(|s| s.id.clone())
    };
    if let Some(id) = pick.clone() {
        h.state_mut().select(id.clone());
        shoot(&mut h, &out, "02_review");
        h.state_mut().open_replay(id, None);
        settle(&mut h, |d| d.replay.is_some() && d.job.is_none());
        if let Some(r) = h.state_mut().replay.as_mut() {
            // Land on the second note so the banner, list and ticks all show.
            r.step_note(true);
            r.step_note(true);
        }
        shoot(&mut h, &out, "03_replay");
        theme::set_appearance(&h.ctx, Appearance::Light);
        shoot(&mut h, &out, "07_replay_light");
        h.state_mut().replay = None;
        shoot(&mut h, &out, "06_review_light");
        theme::set_appearance(&h.ctx, Appearance::Dark);
    }
    h.state_mut().open_settings(SettingsTab::Connection);
    shoot(&mut h, &out, "04_settings");
    h.state_mut().settings_open = false;

    // Live demo capture in an isolated, empty data directory.
    let demo = tempfile::tempdir().unwrap();
    let root = Root::open(demo.path().to_path_buf()).unwrap();
    let mut h = harness(root, size);
    theme::set_appearance(&h.ctx, Appearance::Light);
    {
        let d = h.state_mut();
        d.settings.source.mode = Source::Demo;
        d.subject = "Pig 7".into();
        d.title = "Baseline anesthesia".into();
        d.authorized = true;
        d.start(None);
    }
    settle(&mut h, |d| {
        d.recorder.as_ref().is_some_and(|r| r.latest.len() >= 4)
    });
    for _ in 0..40 {
        h.step();
        std::thread::sleep(Duration::from_millis(50));
    }
    {
        let d = h.state_mut();
        d.reclaim();
        if let Some(rec) = d.recorder.as_mut() {
            let _ = rec.marker("Baseline", "", None);
            let _ = rec.marker("Note", "Induction complete, stable vitals", None);
        }
    }
    shoot(&mut h, &out, "05_live_light");
    theme::set_appearance(&h.ctx, Appearance::Dark);
    shoot(&mut h, &out, "05_live");
    h.state_mut().stop(false);
}

/// Frames for the README animation: pig 6 replay playing through a note.
/// `PIGPAL_GIF_DIR=/tmp/frames PIGPAL_SNAPSHOT_DATA=… cargo test --release --lib replay_gif -- --ignored`
#[test]
#[ignore = "writes PNG frames; run explicitly"]
fn replay_gif_frames() {
    let out = PathBuf::from(std::env::var("PIGPAL_GIF_DIR").expect("PIGPAL_GIF_DIR"));
    std::fs::create_dir_all(&out).unwrap();
    let temp = tempfile::tempdir().unwrap();
    copy_dir(
        Path::new(&std::env::var("PIGPAL_SNAPSHOT_DATA").unwrap()),
        temp.path(),
    );
    let root = Root::open(temp.path().to_path_buf()).unwrap();
    let mut h = Harness::builder()
        .wgpu()
        .with_size(Vec2::new(1280.0, 800.0))
        .with_pixels_per_point(1.5)
        .with_max_steps(8)
        .build_eframe(move |cc| Desktop::new(cc, root));
    theme::set_appearance(&h.ctx, Appearance::Dark);
    let id = h
        .state()
        .sessions
        .iter()
        .find(|s| s.subject == "pig 6")
        .map(|s| s.id.clone())
        .expect("pig 6 session");
    h.state_mut().open_replay(id, None);
    settle(&mut h, |d| d.replay.is_some() && d.job.is_none());
    let start: chrono::DateTime<chrono::Utc> = h
        .state()
        .replay
        .as_ref()
        .unwrap()
        .notes()
        .iter()
        .find(|n| n.text.contains("carotid"))
        .map(|n| n.at)
        .unwrap()
        - chrono::Duration::milliseconds(4000);
    for i in 0..90 {
        let at = start + chrono::Duration::milliseconds(i * 100);
        {
            let d = h.state_mut();
            d.toasts.clear();
            d.replay.as_mut().unwrap().freeze_at(at, true);
        }
        h.step();
        h.step();
        let image = h.render().expect("render");
        image.save(out.join(format!("frame_{i:03}.png"))).unwrap();
    }
}

/// The rhythm strip in each state, light and dark, stacked in one image.
/// `PIGPAL_SNAPSHOT_DIR=/tmp/shots cargo test --release rhythm_strip_states -- --ignored`
#[test]
#[ignore = "writes PNG screenshots; run explicitly"]
fn rhythm_strip_states() {
    use crate::rhythm::{Condition, Finding, Level, Status};
    let out = PathBuf::from(std::env::var("PIGPAL_SNAPSHOT_DIR").expect("PIGPAL_SNAPSHOT_DIR"));
    std::fs::create_dir_all(&out).unwrap();
    let finding = |condition: Condition, level, since_s, detail: &str| Finding {
        condition,
        level,
        since_s,
        detail: detail.into(),
    };
    let base = Status {
        level: Level::Ok,
        findings: vec![],
        smoothed_now: Some(0.02),
        smoothed_soon: Some(0.01),
        threshold_now: 0.65,
        threshold_soon: 0.6,
        warmup_left_s: None,
        model_paused: false,
    };
    let states: Vec<(Status, bool)> = vec![
        (Status { warmup_left_s: Some(18.0), smoothed_now: None, ..base.clone() }, false),
        (base.clone(), false),
        (
            Status {
                level: Level::Watch,
                findings: vec![finding(Condition::PulseLost, Level::Watch, 588.0,
                    "Arterial waveform is flat while the ECG still shows a rhythm. Check for a pulseless rhythm, or a flushed or clamped line.")],
                ..base.clone()
            },
            false,
        ),
        (
            Status {
                level: Level::Alarm,
                smoothed_now: Some(0.86),
                findings: vec![
                    finding(Condition::NoHeartbeat, Level::Alarm, 560.0, "Monitor heart rate is 0 and the arterial pulse is gone."),
                    finding(Condition::VtVf, Level::Alarm, 470.0, "Model score 86% over the last 30 s. Check the ECG trace now."),
                    finding(Condition::PulseLost, Level::Alarm, 520.0, ""),
                ],
                ..base.clone()
            },
            false,
        ),
        (
            Status {
                level: Level::Alarm,
                smoothed_now: Some(0.86),
                findings: vec![finding(Condition::VtVf, Level::Alarm, 470.0, "Model score 86% over the last 30 s. Check the ECG trace now.")],
                ..base.clone()
            },
            true,
        ),
    ];
    for (name, appearance) in [
        ("rhythm_strip_dark", Appearance::Dark),
        ("rhythm_strip_light", Appearance::Light),
    ] {
        let states = states.clone();
        let mut h = Harness::builder()
            .wgpu()
            .with_size(Vec2::new(760.0, 820.0))
            .with_pixels_per_point(2.0)
            .build_ui(move |ui| {
                // Fonts load on the first frame and apply from the next.
                if !ui
                    .ctx()
                    .fonts(|f| f.families().iter().any(|f| *f == theme::semibold_family()))
                {
                    configure_style(ui.ctx());
                    theme::set_appearance(ui.ctx(), appearance);
                    return;
                }
                egui::Frame::new()
                    .fill(theme::bg())
                    .inner_margin(Margin::same(24))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        for (status, acked) in &states {
                            parts::rhythm_strip(ui, status, 600.0, *acked);
                            ui.add_space(14.0);
                        }
                    });
            });
        for _ in 0..4 {
            h.step();
        }
        h.render()
            .expect("render")
            .save(out.join(format!("{name}.png")))
            .unwrap();
    }
}

/// Live screen with the rhythm strip, fed real Waveline records over localhost.
/// `PIGPAL_SNAPSHOT_DIR=/tmp/shots PIGPAL_RHYTHM_SESSION=<saved session dir> PIGPAL_RHYTHM_FROM=6900 \
///  cargo test --release --lib live_rhythm -- --ignored`
/// The session directory is only read.
#[test]
#[ignore = "writes PNG screenshots; run explicitly"]
fn live_rhythm() {
    let out = PathBuf::from(std::env::var("PIGPAL_SNAPSHOT_DIR").expect("PIGPAL_SNAPSHOT_DIR"));
    std::fs::create_dir_all(&out).unwrap();
    let session =
        PathBuf::from(std::env::var("PIGPAL_RHYTHM_SESSION").expect("PIGPAL_RHYTHM_SESSION"));
    let from: usize = std::env::var("PIGPAL_RHYTHM_FROM")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let count: usize = std::env::var("PIGPAL_RHYTHM_COUNT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(660);
    let pace_ms: u64 = std::env::var("PIGPAL_RHYTHM_PACE_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(150);
    let meta: crate::store::Session =
        crate::store::read_json(&session.join("session.json")).unwrap();
    let mut records = Vec::new();
    for segment in &meta.segments {
        let Ok(bytes) = std::fs::read(session.join("segments").join(&segment.id).join("wire.bin"))
        else {
            continue;
        };
        let mut framer = crate::waveline::Framer::default();
        let mut offset = 0;
        for chunk in bytes.chunks(4096) {
            for r in framer.push(chunk) {
                let start = r.stream_offset as usize;
                records.push(bytes[start..start + crate::waveline::RECORD_LEN].to_vec());
                offset = start;
            }
        }
        let _ = offset;
    }
    let records: Vec<Vec<u8>> = records.into_iter().skip(from).take(count).collect();
    assert!(!records.is_empty(), "no records in range");
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();

    let demo = tempfile::tempdir().unwrap();
    let root = Root::open(demo.path().to_path_buf()).unwrap();
    let mut h = harness(root, Vec2::new(1280.0, 900.0));
    {
        let d = h.state_mut();
        d.settings.source = SourceConfig {
            mode: Source::TcpListen,
            host: "127.0.0.1".into(),
            bind: "127.0.0.1".into(),
            port,
            hl7: false,
            ..SourceConfig::default()
        };
        d.subject = "Pig 6 (replayed)".into();
        d.title = "Rhythm watch check".into();
        d.authorized = true;
        d.start(None);
    }
    let sender = std::thread::spawn(move || {
        let mut stream = loop {
            if let Ok(s) = std::net::TcpStream::connect(("127.0.0.1", port)) {
                break s;
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        for r in records {
            use std::io::Write;
            stream.write_all(&r).unwrap();
            std::thread::sleep(Duration::from_millis(pace_ms));
        }
    });
    let mut shots = 0;
    let wanted = [
        ("live_rhythm_ok", crate::rhythm::Level::Ok),
        ("live_rhythm_alarm", crate::rhythm::Level::Alarm),
    ];
    let started = Instant::now();
    while !sender.is_finished() || started.elapsed() < Duration::from_secs(2) {
        h.step();
        std::thread::sleep(Duration::from_millis(40));
        let d = h.state_mut();
        d.reclaim();
        let level = d
            .recorder
            .as_ref()
            .and_then(|r| r.rhythm.as_ref())
            .map(|w| w.status())
            .filter(|s| s.warmup_left_s.is_none())
            .map(|s| s.level);
        if shots < wanted.len() && level == Some(wanted[shots].1) {
            shoot(&mut h, &out, wanted[shots].0);
            shots += 1;
        }
    }
    theme::set_appearance(&h.ctx, Appearance::Light);
    shoot(&mut h, &out, "live_rhythm_end_light");
    theme::set_appearance(&h.ctx, Appearance::Dark);
    shoot(&mut h, &out, "live_rhythm_end");
    let d = h.state_mut();
    d.reclaim();
    let rows: Vec<String> = d
        .recorder
        .as_ref()
        .unwrap()
        .timeline
        .iter()
        .filter(|e| e.kind == "rhythm")
        .map(|e| format!("{} {}", e.data["change"], e.data["label"]))
        .collect();
    println!("rhythm events: {rows:#?}");
    d.stop(false);
}
