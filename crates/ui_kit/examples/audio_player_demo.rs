//! `cargo run -p ui_kit --example audio_player_demo -- --screenshot out.png [--file x.wav]`

use std::path::PathBuf;

use ui_kit::audio_player::InlineAudioPlayer;
use ui_kit::dear_app::imgui::{Condition, Context};
use ui_kit::{fonts, screenshot, theme};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let (mut out, mut file) = (None, None);
    while let Some(flag) = args.next() {
        let value = args.next().unwrap_or_else(|| panic!("{flag} needs a value"));
        match flag.as_str() {
            "--screenshot" => out = Some(PathBuf::from(value)),
            "--file" => file = Some(PathBuf::from(value)),
            other => panic!("unknown argument {other}"),
        }
    }
    let mut player = InlineAudioPlayer::new();
    match &file {
        Some(path) => player.load_file(path, "")?,
        None => {
            let tone = (0..44_100).map(|i| (i as f32 * 440.0 * std::f32::consts::TAU / 44_100.0).sin() * 0.2).collect();
            player.load_samples(tone, 44_100, "tone_440hz.wav", "")
        }
    }
    let Some(out) = out else {
        player.play(None)?;
        while player.is_playing() {
            std::thread::sleep(std::time::Duration::from_millis(50));
            player.update();
        }
        return Ok(());
    };
    player.seek(0.4)?;
    let mut ctx = Context::create();
    ctx.set_ini_filename(None::<PathBuf>)?;
    fonts::install(&mut ctx);
    theme::apply(ctx.style_mut(), &theme::get_theme(theme::DEFAULT_THEME_ID), &theme::ColorOverrides::new(), 1.0);
    screenshot::render_png(&out, &mut ctx, (720, 140), 8, theme::tokens().background, |ui| {
        ui.window("Audio Player").position([0.0, 0.0], Condition::Always).size([720.0, 140.0], Condition::Always).build(|| player.draw(ui, "demo"));
    })
}
