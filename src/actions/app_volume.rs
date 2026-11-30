//! Output App Volume action: controls the volume (and, on dial press, mute) of every
//! audio stream belonging to a chosen application, or to whichever game Steam is
//! running (see [`crate::steam`]).
//!
//! The key/encoder shows the app or game name and a live level bar aggregated
//! across its streams (mean volume; muted only when every stream is). With the
//! Steam target and no game playing, it reads "No game".

use openaction::*;
use serde::{Deserialize, Serialize};

use crate::color::BarColors;
use crate::command::{AppTarget, Command};
use crate::pw::{AppDesc, PwHandle};
use crate::refresh::Refresher;
use crate::ui::VolumeUi;

#[derive(Serialize, Deserialize, Clone)]
#[serde(default)]
pub struct AppVolumeSettings {
	/// `application.name` to control (e.g. "Firefox", "spotify").
	pub app: Option<String>,
	/// Control the game Steam is running instead, following it from game to
	/// game; `app` is then ignored.
	pub steam_game: bool,
	/// Custom label shown on the key.
	pub name: String,
	/// Step per key press / dial tick, in percent (clamped to 1–20).
	pub step: u8,
	/// What a Keypad press does: volume up, down, or toggle mute.
	pub mode: super::KeyMode,
	/// User-configurable level-bar colours (unmuted / muted).
	#[serde(flatten)]
	pub colors: BarColors,
	/// Custom icon and 100%-limit.
	#[serde(flatten)]
	pub ui: VolumeUi,
}

impl Default for AppVolumeSettings {
	fn default() -> Self {
		Self {
			app: None,
			steam_game: false,
			name: String::new(),
			step: 5,
			mode: super::KeyMode::Up,
			colors: BarColors::default(),
			ui: VolumeUi::default(),
		}
	}
}

#[derive(Serialize)]
struct AppsMessage {
	event: &'static str,
	apps: Vec<AppDesc>,
}

/// What the key controls: the Steam game, the chosen app, or nothing yet.
pub fn target(settings: &AppVolumeSettings) -> Option<AppTarget> {
	if settings.steam_game {
		return Some(AppTarget::SteamGame);
	}
	settings
		.app
		.as_deref()
		.filter(|s| !s.is_empty())
		.map(|app| AppTarget::Name(app.to_owned()))
}

/// The label shown when the Steam target has no game playing.
const NO_GAME: &str = "No game";

/// The key label: the custom name if set, else the application or game name,
/// else "App". With the Steam target, "No game" while none is playing, custom
/// name or not, so an idle key never passes for a live one.
pub fn label(settings: &AppVolumeSettings, pw: &PwHandle) -> String {
	let resolved = match target(settings) {
		Some(AppTarget::SteamGame) => match pw.steam_game() {
			Some(game) => game.name,
			None => return NO_GAME.to_owned(),
		},
		Some(AppTarget::Name(app)) => app,
		None => "App".to_owned(),
	};
	if settings.name.is_empty() {
		resolved
	} else {
		settings.name.clone()
	}
}

pub struct AppVolumeAction {
	pub pw: PwHandle,
	pub refresher: Refresher,
}

#[async_trait]
impl Action for AppVolumeAction {
	const UUID: &'static str = super::action_uuid!("appvolume");
	type Settings = AppVolumeSettings;

	async fn key_down(
		&self,
		instance: &Instance,
		settings: &Self::Settings,
	) -> OpenActionResult<()> {
		let _event = crate::trace::Event::start(instance, "key_down");
		let step = super::step_fraction(settings.step);
		match settings.mode {
			super::KeyMode::Up => self.adjust(instance, settings, step).await,
			super::KeyMode::Down => self.adjust(instance, settings, -step).await,
			super::KeyMode::Mute => self.toggle_mute(instance, settings).await,
		}
	}

	async fn dial_rotate(
		&self,
		instance: &Instance,
		settings: &Self::Settings,
		ticks: i16,
		_pressed: bool,
	) -> OpenActionResult<()> {
		let _event = crate::trace::Event::start(instance, "dial_rotate");
		let step = super::step_fraction(settings.step);
		self.adjust(instance, settings, ticks as f32 * step).await
	}

	async fn dial_down(
		&self,
		instance: &Instance,
		settings: &Self::Settings,
	) -> OpenActionResult<()> {
		let _event = crate::trace::Event::start(instance, "dial_down");
		self.toggle_mute(instance, settings).await
	}

	async fn touch_tap(
		&self,
		instance: &Instance,
		settings: &Self::Settings,
		_position: (u16, u16),
		_hold: bool,
	) -> OpenActionResult<()> {
		let _event = crate::trace::Event::start(instance, "touch_tap");
		self.toggle_mute(instance, settings).await
	}

	async fn will_appear(
		&self,
		instance: &Instance,
		settings: &Self::Settings,
	) -> OpenActionResult<()> {
		self.refresher.set_app(&instance.instance_id, settings);
		crate::display::encoder_layout(instance).await?;
		show(instance, settings, &self.pw, self.state(settings)).await
	}

	async fn will_disappear(
		&self,
		instance: &Instance,
		_settings: &Self::Settings,
	) -> OpenActionResult<()> {
		self.refresher.forget_app(&instance.instance_id);
		crate::display::forget_preview(&instance.instance_id);
		Ok(())
	}

	async fn did_receive_settings(
		&self,
		instance: &Instance,
		settings: &Self::Settings,
	) -> OpenActionResult<()> {
		self.refresher.set_app(&instance.instance_id, settings);
		show(instance, settings, &self.pw, self.state(settings)).await
	}

	async fn property_inspector_did_appear(
		&self,
		instance: &Instance,
		_settings: &Self::Settings,
	) -> OpenActionResult<()> {
		instance
			.send_to_property_inspector(AppsMessage {
				event: "apps",
				apps: self.pw.apps(),
			})
			.await
	}
}

impl AppVolumeAction {
	/// Live aggregate (volume_cubic, mute) of the target's streams, or `None`
	/// when no target is configured or it isn't currently playing.
	fn state(&self, settings: &AppVolumeSettings) -> Option<(f32, bool)> {
		target(settings).and_then(|t| self.pw.app_state(&t))
	}

	async fn adjust(
		&self,
		instance: &Instance,
		settings: &AppVolumeSettings,
		delta_cubic: f32,
	) -> OpenActionResult<()> {
		let Some(target) = target(settings) else {
			return Ok(());
		};
		let live = self.pw.app_state(&target);
		let (cur, mute) = live.unwrap_or((0.0, false));
		// Adjusting the volume of a muted app unmutes it.
		if mute {
			self.pw
				.send(Command::SetAppMute(target.clone(), Some(false)));
		}
		let delta = settings.ui.limit_delta(cur, delta_cubic);
		self.pw.send(Command::AdjustAppVolume(target, delta));
		// Optimistic render so the bar moves instantly (the real Props event will
		// reconcile a moment later).
		let next = (cur + delta).clamp(0.0, settings.ui.max_cubic());
		show(instance, settings, &self.pw, live.map(|_| (next, false))).await
	}

	async fn toggle_mute(
		&self,
		instance: &Instance,
		settings: &AppVolumeSettings,
	) -> OpenActionResult<()> {
		let Some(target) = target(settings) else {
			return Ok(());
		};
		// The command is applied asynchronously, so render the flipped state
		// optimistically (the Props event will reconcile a moment later).
		let live = self.pw.app_state(&target);
		self.pw.send(Command::SetAppMute(target, None));
		show(
			instance,
			settings,
			&self.pw,
			live.map(|(vol, mute)| (vol, !mute)),
		)
		.await
	}
}

/// Draw an App Volume surface with `live` (volume_cubic, mute), `None` while its
/// target isn't playing. Shared with the out-of-band [`crate::refresh`] task.
pub async fn show(
	instance: &Instance,
	settings: &AppVolumeSettings,
	pw: &PwHandle,
	live: Option<(f32, bool)>,
) -> OpenActionResult<()> {
	let text = label(settings, pw);
	crate::display::app(
		instance,
		crate::display::Label::from_field(&settings.name, &text),
		live,
		settings.steam_game,
		&settings.colors,
		&settings.ui,
	)
	.await
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::pw::SteamGame;

	#[test]
	fn label_prefers_custom_name() {
		let pw = PwHandle::fake(None, &[]);
		let custom = AppVolumeSettings {
			app: Some("Brave".to_owned()),
			name: "Browser".to_owned(),
			..AppVolumeSettings::default()
		};
		assert_eq!(label(&custom, &pw), "Browser");
		let plain = AppVolumeSettings {
			app: Some("Brave".to_owned()),
			..AppVolumeSettings::default()
		};
		assert_eq!(label(&plain, &pw), "Brave");
		assert_eq!(label(&AppVolumeSettings::default(), &pw), "App");
	}

	#[test]
	fn steam_target_follows_the_running_game() {
		let pw = PwHandle::fake(None, &[]);
		let steam = AppVolumeSettings {
			app: Some("Brave".to_owned()),
			steam_game: true,
			..AppVolumeSettings::default()
		};
		assert_eq!(target(&steam), Some(AppTarget::SteamGame));
		assert_eq!(label(&steam, &pw), "No game");
		assert_eq!(pw.app_state(&AppTarget::SteamGame), None);

		pw.set_steam_game(Some(SteamGame {
			name: "Outer Wilds".to_owned(),
			volume_cubic: 0.5,
			mute: false,
		}));
		assert_eq!(label(&steam, &pw), "Outer Wilds");
		assert_eq!(pw.app_state(&AppTarget::SteamGame), Some((0.5, false)));

		// A custom label names the key while a game plays, never when none does.
		let custom = AppVolumeSettings {
			name: "Jeu".to_owned(),
			..steam
		};
		assert_eq!(label(&custom, &pw), "Jeu");
		pw.set_steam_game(None);
		assert_eq!(label(&custom, &pw), "No game");
	}
}
