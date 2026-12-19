//! OpenDeck PipeWire audio control plugin — native Rust, no Node.js.
//!
//! The plugin process is launched by OpenDeck and speaks the Elgato/OpenAction
//! WebSocket protocol via the `openaction` crate. All audio control goes through
//! a dedicated PipeWire main-loop thread (see [`pw`]).

mod actions;
mod color;
mod command;
mod display;
mod names;
mod pw;
mod refresh;
mod render;
mod steam;
mod trace;
mod ui;

use actions::{
	app_volume, device_volume, input_volume, mic_volume, output, push_to_talk, switch_input, volume,
};
use openaction::global_events::*;
use openaction::*;

/// Plugin-wide events: the device names kept in the global settings.
struct Global {
	pw: pw::PwHandle,
	refresher: refresh::Refresher,
}

#[async_trait]
impl GlobalEventHandler for Global {
	async fn plugin_ready(&self) -> OpenActionResult<()> {
		get_global_settings().await
	}

	async fn did_receive_global_settings(
		&self,
		event: DidReceiveGlobalSettingsEvent,
	) -> OpenActionResult<()> {
		match serde_json::from_value(event.payload.settings) {
			Ok(settings) => names::store(settings),
			Err(error) => log::warn!("unreadable global settings, ignored: {error}"),
		}
		refresh::refresh_all(&self.pw, &self.refresher).await;
		Ok(())
	}
}

const USAGE: &str = "\
opendeck-pipewire: PipeWire audio control plugin for OpenDeck, which launches it.
It takes no options of its own.
";

#[tokio::main]
async fn main() -> OpenActionResult<()> {
	let args: Vec<String> = std::env::args().collect();
	if !args.iter().any(|arg| arg == "-port") {
		if matches!(args.get(1).map(String::as_str), Some("-h" | "--help")) {
			print!("{USAGE}");
			return Ok(());
		}
		eprint!("{USAGE}");
		std::process::exit(2);
	}

	// Logs are written to stdout, which OpenDeck redirects into the plugin log
	// file (~/.local/share/opendeck/logs/plugins/<uuid>.log). Timestamps are
	// UTC, to the millisecond: telling a late event from a slow reply needs that.
	{
		use simplelog::*;
		let config = ConfigBuilder::new()
			.set_time_format_custom(format_description!(
				"[year]-[month]-[day] [hour]:[minute]:[second].[subsecond digits:3]"
			))
			.build();
		if let Err(error) = TermLogger::init(
			LevelFilter::Info,
			config,
			TerminalMode::Stdout,
			ColorChoice::Never,
		) {
			eprintln!("Logger initialization failed: {error}");
		}
	}

	// Spin up the PipeWire backend (its own OS thread; not Send-safe for tokio).
	let pw = match pw::start() {
		Ok(handle) => handle,
		Err(error) => {
			log::error!("Failed to start PipeWire backend: {error}");
			// Still connect so OpenDeck doesn't treat the plugin as crashed.
			return run(args).await;
		}
	};

	let refresher = refresh::Refresher::default();

	set_global_event_handler(Box::leak(Box::new(Global {
		pw: pw.clone(),
		refresher: refresher.clone(),
	})));

	register_action(volume::VolumeAction {
		pw: pw.clone(),
		refresher: refresher.clone(),
	})
	.await;
	register_action(output::OutputAction {
		pw: pw.clone(),
		refresher: refresher.clone(),
	})
	.await;
	register_action(app_volume::AppVolumeAction {
		pw: pw.clone(),
		refresher: refresher.clone(),
	})
	.await;
	register_action(device_volume::DeviceVolumeAction {
		pw: pw.clone(),
		refresher: refresher.clone(),
	})
	.await;
	register_action(mic_volume::MicVolumeAction {
		pw: pw.clone(),
		refresher: refresher.clone(),
	})
	.await;
	register_action(input_volume::InputVolumeAction {
		pw: pw.clone(),
		refresher: refresher.clone(),
	})
	.await;
	register_action(switch_input::SwitchInputAction {
		pw: pw.clone(),
		refresher: refresher.clone(),
	})
	.await;
	register_action(push_to_talk::PushToTalkAction { pw: pw.clone() }).await;

	// Re-render visible keys whenever PipeWire state changes out-of-band (volume
	// changed by wpctl, media keys, another app…). The PipeWire thread signals
	// changes on the watch channel; we coalesce bursts and redraw once each.
	{
		let pw = pw.clone();
		let refresher = refresher.clone();
		tokio::spawn(async move {
			let mut changes = pw.subscribe();
			loop {
				let start = std::time::Instant::now();
				refresh::refresh_all(&pw, &refresher).await;
				trace::slow_refresh(start);
				if changes.changed().await.is_err() {
					break;
				}
			}
		});
	}

	run(args).await
}
