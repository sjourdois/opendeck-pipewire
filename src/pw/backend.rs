//! The PipeWire main-loop thread.
//!
//! Everything here runs on the single dedicated PipeWire thread (not `Send`):
//! registry discovery of sink/source nodes, sound-card `Device`s and the
//! `default` metadata; handling commands from the actions; and reading back
//! node Props / device Route params to keep the published state current.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use anyhow::Result;

use crate::command::{AppTarget, Command};

use super::bluez::{self, ProfileInfo};
use super::pod::{set_device_profile, set_device_route, set_node_props};
use super::{AppDesc, Channels, SinkDesc, SinkSnapshot, SteamGame};

/// Per-node info we track to resolve and mutate the default sink.
struct NodeRef {
	name: String,
	description: String,
	is_sink: bool,
	is_source: bool,
	is_stream: bool,
	/// For an application output stream: its `application.name`.
	app_name: Option<String>,
	/// For an application output stream: the Steam game it belongs to, if Steam
	/// launched its process (see [`crate::steam`]).
	steam_game: Option<u64>,
	/// `node.link-group`, shared by the two halves of a loopback: it is what ties
	/// a routable stream to the sink applications actually feed.
	link_group: Option<String>,
	/// For a hardware sink: the owning `Device` object id and the route's
	/// `card.profile.device` index, used to set the hardware (route) volume.
	device_id: Option<u32>,
	route_device: Option<i32>,
	volume_cubic: f32,
	mute: bool,
	proxy: pipewire::node::Node,
	// Listener must be kept alive for as long as the proxy.
	_listener: pipewire::node::NodeListener,
}

impl NodeRef {
	/// Cache the mute state PipeWire reports through `via` (node Props or the
	/// device route), logging it when it flips.
	fn set_mute(&mut self, mute: bool, via: &str) {
		if mute != self.mute {
			log::info!("{} mute {mute} (from {via})", self.name);
		}
		self.mute = mute;
	}
}

/// A tracked `Device` (sound card) and its output routes, keyed by the route's
/// `device` index (== a node's `card.profile.device`).
struct DeviceRef {
	proxy: pipewire::device::Device,
	routes: HashMap<i32, RouteInfo>,
	/// For a Bluetooth device: its address, its profiles by index, and the
	/// profiles each of its input routes works in, by route index — what it takes
	/// to wake a headset microphone (see [`bluez`]).
	bluez_address: Option<String>,
	profiles: HashMap<i32, ProfileInfo>,
	input_routes: HashMap<i32, Vec<i32>>,
	_listener: pipewire::device::DeviceListener,
}

#[derive(Clone, Copy)]
struct RouteInfo {
	index: i32,
	channels: usize,
}

struct Inner {
	nodes: HashMap<u32, NodeRef>,
	devices: HashMap<u32, DeviceRef>,
	/// `node.name` of the current default sink / source (from "default" metadata).
	default_sink_name: Option<String>,
	default_source_name: Option<String>,
	/// Output streams that carry no `application.name` — loopback and combine
	/// streams — kept as `node.name` -> node id so they can be re-targeted.
	routable_streams: HashMap<String, u32>,
	/// `node.name` of a routable stream -> its `node.link-group`, used to find the
	/// sink it belongs to.
	stream_groups: HashMap<String, String>,
	/// Node id -> `node.name` of the sink it targets, from `target.object` in the
	/// "default" metadata.
	stream_targets: HashMap<u32, String>,
	/// Steam game id -> its name, read once from the game's manifest.
	steam_names: HashMap<u64, String>,
	/// Client id -> the process behind it (`pipewire.sec.pid`), for the streams
	/// of native PipeWire clients, whose nodes don't name their process.
	client_pids: HashMap<u32, u32>,
	/// The "default" metadata proxy + its listener, kept alive while connected.
	_metadata: Option<(
		pipewire::metadata::Metadata,
		pipewire::metadata::MetadataListener,
	)>,
	chans: Channels,
}

impl Inner {
	fn new(chans: Channels) -> Self {
		Self {
			nodes: HashMap::new(),
			devices: HashMap::new(),
			default_sink_name: None,
			default_source_name: None,
			routable_streams: HashMap::new(),
			stream_groups: HashMap::new(),
			stream_targets: HashMap::new(),
			steam_names: HashMap::new(),
			client_pids: HashMap::new(),
			_metadata: None,
			chans,
		}
	}

	/// Publish, for every routable stream, the sink it currently targets and the
	/// sink applications feed it through — its loopback sibling, found by the
	/// `node.link-group` the two halves share.
	fn publish_streams(&self) {
		let targets = self
			.routable_streams
			.iter()
			.filter_map(|(name, id)| {
				self.stream_targets
					.get(id)
					.map(|target| (name.clone(), target.clone()))
			})
			.collect();
		*self.chans.stream_targets.lock().unwrap() = targets;

		let siblings = self
			.stream_groups
			.iter()
			.filter_map(|(name, group)| {
				self.nodes
					.values()
					.find(|n| n.is_sink && n.link_group.as_deref() == Some(group))
					.map(|n| (name.clone(), n.name.clone()))
			})
			.collect();
		*self.chans.stream_sinks.lock().unwrap() = siblings;
	}

	/// Build the (sorted, live volume/mute) descriptor list for sinks or sources.
	/// Node `volume_cubic`/`mute` are kept current from node Props (software sinks)
	/// and from the owning device's Route params (route-controlled USB devices, see
	/// [`update_device_route`]), so this reflects the real volume for both.
	fn node_descs(&self, want_sink: bool) -> Vec<SinkDesc> {
		let mut list: Vec<SinkDesc> = self
			.nodes
			.values()
			.filter(|n| if want_sink { n.is_sink } else { n.is_source })
			.map(|n| SinkDesc {
				name: n.name.clone(),
				description: if n.description.is_empty() {
					n.name.clone()
				} else {
					n.description.clone()
				},
				volume_cubic: n.volume_cubic,
				mute: n.mute,
			})
			.collect();
		list.sort_by(|a, b| a.description.cmp(&b.description));
		list
	}

	/// Wake any UI subscribers so they can re-render from the latest state.
	fn bump(&self) {
		self.chans.notify.send_modify(|v| *v = v.wrapping_add(1));
	}

	fn refresh_sinks(&self) {
		*self.chans.sinks.lock().unwrap() = self.node_descs(true);
		// A loopback's sink half often appears after its stream half, so the pairing
		// cannot be resolved when the stream shows up: redo it whenever sinks change.
		self.publish_streams();
		self.bump();
	}

	fn refresh_sources(&self) {
		*self.chans.sources.lock().unwrap() = self.node_descs(false);
		self.bump();
	}

	fn sink_id_by_name(&self, name: &str) -> Option<u32> {
		self.nodes
			.iter()
			.find(|(_, n)| n.is_sink && n.name == name)
			.map(|(id, _)| *id)
	}

	fn source_id_by_name(&self, name: &str) -> Option<u32> {
		self.nodes
			.iter()
			.find(|(_, n)| n.is_source && n.name == name)
			.map(|(id, _)| *id)
	}

	/// When `source` is the microphone of a Bluetooth headset in a profile without
	/// one, switch the headset to a profile that has it; the configured default
	/// then takes as soon as the microphone appears.
	fn wake_headset(&self, source: &str) {
		if self.source_id_by_name(source).is_some() {
			return;
		}
		let Some(address) = bluez::source_address(source) else {
			return;
		};
		let Some(dev) = self
			.devices
			.values()
			.find(|d| d.bluez_address.as_deref() == Some(address.as_str()))
		else {
			log::warn!("no Bluetooth device {address} for '{source}'");
			return;
		};
		match bluez::headset_profile(&dev.profiles, &dev.input_routes) {
			Some(index) => {
				log::info!("switching {address} to profile {index} for '{source}'");
				set_device_profile(&dev.proxy, index);
			}
			None => log::warn!("Bluetooth device {address} has no profile with an input"),
		}
	}

	/// The device and hardware route a node sits on, once that route is known.
	fn route_of(&self, n: &NodeRef) -> Option<(&DeviceRef, i32, RouteInfo)> {
		let dev = self.devices.get(&n.device_id?)?;
		let route_device = n.route_device?;
		let route = dev.routes.get(&route_device)?;
		Some((dev, route_device, *route))
	}

	/// Apply a volume/mute change to a node (sink or source), using the hardware
	/// route when it has one (USB headsets/mics etc.), else the node's Props.
	fn apply_node(&self, node_id: u32, linear: Option<f32>, mute: Option<bool>) {
		let Some(n) = self.nodes.get(&node_id) else {
			return;
		};
		if let Some((dev, route_device, route)) = self.route_of(n) {
			set_device_route(
				&dev.proxy,
				route.index,
				route_device,
				linear,
				mute,
				route.channels,
			);
			return;
		}
		set_node_props(&n.proxy, linear, mute);
	}

	/// Republish the distinct applications producing audio, each with its
	/// aggregate volume/mute: the mean of its streams' volumes, and muted only
	/// when every stream is muted. The `BTreeMap` keeps the list name-sorted.
	fn refresh_apps(&self) {
		use std::collections::BTreeMap;

		let mut by_app: BTreeMap<String, (f32, u32, bool)> = BTreeMap::new();
		for n in self.nodes.values().filter(|n| n.is_stream) {
			let Some(app) = n.app_name.as_deref().filter(|s| !s.is_empty()) else {
				continue;
			};
			let entry = by_app.entry(app.to_owned()).or_insert((0.0, 0, true));
			entry.0 += n.volume_cubic;
			entry.1 += 1;
			entry.2 &= n.mute;
		}
		*self.chans.apps.lock().unwrap() = by_app
			.into_iter()
			.map(|(name, (sum, count, mute))| AppDesc {
				name,
				volume_cubic: sum / count as f32,
				mute,
			})
			.collect();
		*self.chans.steam_game.lock().unwrap() = self.steam_game_id().map(|id| {
			let streams = self.app_streams(&AppTarget::SteamGame);
			SteamGame {
				name: self.steam_names.get(&id).cloned().unwrap_or_default(),
				volume_cubic: streams.iter().map(|n| n.volume_cubic).sum::<f32>()
					/ streams.len() as f32,
				mute: streams.iter().all(|n| n.mute),
			}
		});
		self.bump();
	}

	/// The Steam game currently producing audio. Steam runs one game at a time;
	/// should two ever overlap, the stream with the highest id decides, so the
	/// choice stays put while both play.
	fn steam_game_id(&self) -> Option<u64> {
		self.nodes
			.iter()
			.filter_map(|(id, n)| Some((*id, n.steam_game?)))
			.max_by_key(|(id, _)| *id)
			.map(|(_, game)| game)
	}

	/// The application streams `target` designates.
	fn app_streams(&self, target: &AppTarget) -> Vec<&NodeRef> {
		let game = match target {
			AppTarget::SteamGame => self.steam_game_id(),
			AppTarget::Name(_) => None,
		};
		self.nodes
			.values()
			.filter(|n| n.is_stream)
			.filter(|n| match target {
				AppTarget::Name(app) => n
					.app_name
					.as_deref()
					.is_some_and(|a| a.eq_ignore_ascii_case(app)),
				AppTarget::SteamGame => game.is_some() && n.steam_game == game,
			})
			.collect()
	}

	fn default_sink_id(&self) -> Option<u32> {
		self.sink_id_by_name(self.default_sink_name.as_deref()?)
	}

	fn default_source_id(&self) -> Option<u32> {
		self.source_id_by_name(self.default_source_name.as_deref()?)
	}

	/// Recompute the published snapshots from the default sink / source state.
	fn publish(&self) {
		// Publish the resolved default names for the cycling pickers.
		*self.chans.default_sink_name.lock().unwrap() = self.default_sink_name.clone();
		*self.chans.default_source_name.lock().unwrap() = self.default_source_name.clone();
		if let Some(id) = self.default_sink_id() {
			let n = &self.nodes[&id];
			*self.chans.state.lock().unwrap() = SinkSnapshot {
				volume_cubic: n.volume_cubic,
				mute: n.mute,
				known: true,
			};
		}
		if let Some(id) = self.default_source_id() {
			let n = &self.nodes[&id];
			*self.chans.source_state.lock().unwrap() = SinkSnapshot {
				volume_cubic: n.volume_cubic,
				mute: n.mute,
				known: true,
			};
		}
		self.bump();
	}

	/// Forget every tracked object after a disconnect: their proxies belong to the
	/// now-dead core, and the next connection rediscovers everything from a fresh
	/// registry. The emptied lists are republished so the UI reflects the gap.
	fn reset(&mut self) {
		self.nodes.clear();
		self.devices.clear();
		self._metadata = None;
		self.default_sink_name = None;
		self.default_source_name = None;
		self.routable_streams.clear();
		self.stream_groups.clear();
		self.stream_targets.clear();
		self.client_pids.clear();
		self.publish_streams();
		self.refresh_sinks();
		self.refresh_sources();
		self.refresh_apps();
	}
}

/// How long to wait before re-dialing the daemon after a lost connection (also
/// the retry interval while it is still down, e.g. mid-`restart`).
const RECONNECT_DELAY: std::time::Duration = std::time::Duration::from_millis(500);

pub(super) fn run_loop(rx: pipewire::channel::Receiver<Command>, chans: Channels) -> Result<()> {
	use pipewire::context::ContextRc;
	use pipewire::main_loop::MainLoopRc;

	pipewire::init();

	let main_loop = MainLoopRc::new(None)?;
	let inner = Rc::new(RefCell::new(Inner::new(chans)));

	// --- Commands from actions, delivered inside this loop ---
	// Attached once for the thread's whole life: the receiver survives reconnects,
	// so commands keep flowing after the PipeWire daemon is restarted.
	let inner_c = inner.clone();
	let _recv = rx.attach(main_loop.loop_(), move |cmd| {
		on_command(&inner_c, cmd);
	});

	// Reconnect loop: `systemctl --user restart pipewire` (or any daemon crash)
	// severs the connection and fires a fatal core error, which quits the inner
	// `run()`. We then drop the dead connection, clear the stale object state, and
	// dial back in — rediscovering everything from the fresh registry.
	loop {
		let context = ContextRc::new(&main_loop, None)?;
		let core = match context.connect_rc(None) {
			Ok(core) => core,
			Err(error) => {
				log::warn!("PipeWire connect failed: {error}; retrying");
				std::thread::sleep(RECONNECT_DELAY);
				continue;
			}
		};
		// A ref-counted registry so the `global` callback below can bind new objects.
		let registry = core.get_registry_rc()?;

		// A fatal error on the core object (id 0) — most often the daemon going
		// away — is our disconnect signal: quit the loop so we reconnect below.
		let ml = main_loop.clone();
		let _core_listener = core
			.add_listener_local()
			.error(move |id, _seq, res, message| {
				log::warn!("core error (id {id}, res {res}): {message}");
				// `-ENOENT` on the core means we touched an object that had already
				// gone: a node removed mid-bind, or one the session manager hid from
				// us (WirePlumber's `hide-parent` revokes permissions on nodes we may
				// have seen a moment earlier). The connection itself is healthy, and
				// reconnecting would only replay the same race forever.
				const ENOENT: i32 = -2;
				if id == pipewire::core::PW_ID_CORE && res != ENOENT {
					ml.quit();
				}
			})
			.register();

		// --- Registry: discover audio sink nodes and the default-sink metadata ---
		let reg_for_cb = registry.clone();
		let inner_g = inner.clone();
		let inner_r = inner.clone();
		let _registry_listener = registry
			.add_listener_local()
			.global(move |global| on_global(&inner_g, &reg_for_cb, global))
			.global_remove(move |id| on_global_remove(&inner_r, id))
			.register();

		log::info!("PipeWire backend connected; entering main loop");
		main_loop.run();

		// `run()` only returns once the core error quit it, i.e. the connection
		// dropped. Clear the stale nodes/devices/metadata while their (dead) core
		// still exists, then let the connection objects drop and reconnect.
		inner.borrow_mut().reset();
		log::warn!("PipeWire connection lost; reconnecting in {RECONNECT_DELAY:?}");
		std::thread::sleep(RECONNECT_DELAY);
	}
}

fn on_global(
	inner: &Rc<RefCell<Inner>>,
	registry: &pipewire::registry::Registry,
	global: &pipewire::registry::GlobalObject<&pipewire::spa::utils::dict::DictRef>,
) {
	use pipewire::types::ObjectType;

	let Some(props) = global.props else { return };

	match global.type_ {
		ObjectType::Node => {
			let media_class = props.get("media.class").unwrap_or("");
			let is_sink = is_class(media_class, "Audio/Sink");
			let is_source = is_class(media_class, "Audio/Source");
			// Only streams carrying an `application.name` count as apps; this
			// excludes the internal combine/loopback streams (which have none).
			let app_name: Option<String> = props.get("application.name").map(str::to_owned);
			let is_stream = media_class == "Stream/Output/Audio" && app_name.is_some();
			// Those same internal streams are what a virtual sink sends through, so
			// remember their ids: re-targeting one is how a loopback's destination is
			// switched. They are not bound as nodes — only the id/name pair is kept.
			if media_class == "Stream/Output/Audio"
				&& app_name.is_none()
				&& let Some(name) = props.get("node.name")
			{
				let mut b = inner.borrow_mut();
				b.routable_streams.insert(name.to_owned(), global.id);
				if let Some(group) = props.get("node.link-group") {
					b.stream_groups.insert(name.to_owned(), group.to_owned());
				}
				b.publish_streams();
			}
			if !is_sink && !is_source && !is_stream {
				return;
			}

			let device_id = props.get("device.id").and_then(|s| s.parse::<u32>().ok());
			let route_device = props
				.get("card.profile.device")
				.and_then(|s| s.parse::<i32>().ok());
			let name = props.get("node.name").unwrap_or("").to_owned();
			let description = if is_stream {
				props
					.get("media.name")
					.map(str::to_owned)
					.or_else(|| app_name.clone())
					.unwrap_or_else(|| name.clone())
			} else {
				props
					.get("node.description")
					.or_else(|| props.get("node.nick"))
					.unwrap_or("")
					.to_owned()
			};

			// Bind the node so we can read its Props (volume/mute) and set them.
			let node: pipewire::node::Node = match registry.bind(global) {
				Ok(n) => n,
				Err(e) => {
					log::warn!("Failed to bind node {}: {e}", global.id);
					return;
				}
			};

			let id = global.id;
			let inner_param = inner.clone();
			let inner_info = inner.clone();
			let listener = node
				.add_listener_local()
				.info(move |info| {
					// Full props (unlike the registry global) carry
					// `card.profile.device`, needed to address the hardware route,
					// and a stream's `application.process.id`.
					if let Some(props) = info.props() {
						if is_stream
							&& info
								.change_mask()
								.contains(pipewire::node::NodeChangeMask::PROPS)
						{
							let game = steam_game(&inner_info, props);
							if let Some(n) = inner_info.borrow_mut().nodes.get_mut(&id) {
								n.steam_game = game;
							}
							inner_info.borrow().refresh_apps();
						}
						let rd = props
							.get("card.profile.device")
							.and_then(|s| s.parse::<i32>().ok());
						let did = props.get("device.id").and_then(|s| s.parse::<u32>().ok());
						if let Some(n) = inner_info.borrow_mut().nodes.get_mut(&id) {
							if rd.is_some() {
								n.route_device = rd;
							}
							if did.is_some() {
								n.device_id = did;
							}
						}
					}
				})
				.param(move |_seq, param_type, _index, _next, pod| {
					if param_type == pipewire::spa::param::ParamType::Props
						&& let Some(pod) = pod
					{
						update_node_from_props(&inner_param, id, pod);
					}
				})
				.register();

			// Ask to be notified of the Props param now and on change.
			node.subscribe_params(&[pipewire::spa::param::ParamType::Props]);

			log::info!(
				"tracking {} {id} '{}'",
				if is_sink {
					"sink"
				} else if is_source {
					"source"
				} else {
					"stream"
				},
				if is_stream {
					app_name.as_deref().unwrap_or("")
				} else {
					&name
				}
			);
			inner.borrow_mut().nodes.insert(
				id,
				NodeRef {
					name,
					description,
					is_sink,
					is_source,
					is_stream,
					app_name: if is_stream { app_name } else { None },
					steam_game: None,
					link_group: props.get("node.link-group").map(str::to_owned),
					device_id,
					route_device,
					volume_cubic: 0.0,
					mute: false,
					proxy: node,
					_listener: listener,
				},
			);
			// A new sink/source for a known device can mean its hardware profile
			// changed (e.g. Astro A50 game<->chat); re-read that device's routes
			// so the new route index/device is available for volume control.
			if let Some(dev_id) = device_id
				&& let Some(dev) = inner.borrow().devices.get(&dev_id)
			{
				dev.proxy
					.enum_params(0, Some(pipewire::spa::param::ParamType::Route), 0, u32::MAX);
			}

			let b = inner.borrow();
			b.refresh_sinks();
			b.refresh_sources();
			b.refresh_apps();
		}

		ObjectType::Client => {
			if let Some(pid) = props.get("pipewire.sec.pid").and_then(|s| s.parse().ok()) {
				inner.borrow_mut().client_pids.insert(global.id, pid);
			}
		}

		ObjectType::Metadata => {
			// The "default" metadata holds the default sink/source names.
			if props.get("metadata.name") != Some("default") {
				return;
			}
			let metadata: pipewire::metadata::Metadata = match registry.bind(global) {
				Ok(m) => m,
				Err(e) => {
					log::warn!("Failed to bind 'default' metadata: {e}");
					return;
				}
			};

			let inner_m = inner.clone();
			let listener = metadata
				.add_listener_local()
				.property(move |subject, key, _type, value| {
					// `target.object` is keyed by the stream's node id and its value is a
					// bare `node.name` (the {"name":...} form is rejected by WirePlumber),
					// so it is read before the JSON-shaped default.* keys below.
					if key == Some("target.object") {
						let mut b = inner_m.borrow_mut();
						match value {
							Some(v) => {
								b.stream_targets
									.insert(subject, v.trim_matches('"').to_owned());
							}
							None => {
								b.stream_targets.remove(&subject);
							}
						}
						b.publish_streams();
						drop(b);
						inner_m.borrow().publish();
						return 0;
					}
					// Value is JSON, e.g. {"name":"alsa_output...game"}.
					let parsed = value
						.and_then(|v| serde_json::from_str::<serde_json::Value>(v).ok())
						.and_then(|v| v.get("name").and_then(|n| n.as_str()).map(str::to_owned));
					match (key, parsed) {
						(Some("default.audio.sink"), Some(name)) => {
							log::info!("default sink = '{name}'");
							inner_m.borrow_mut().default_sink_name = Some(name);
							inner_m.borrow().publish();
						}
						(Some("default.audio.source"), Some(name)) => {
							log::info!("default source = '{name}'");
							inner_m.borrow_mut().default_source_name = Some(name);
							inner_m.borrow().publish();
						}
						_ => {}
					}
					0
				})
				.register();

			inner.borrow_mut()._metadata = Some((metadata, listener));
		}

		ObjectType::Device => {
			// Track audio cards so we can set hardware (route) volume.
			if !props.get("media.class").unwrap_or("").starts_with("Audio/") {
				return;
			}
			let device: pipewire::device::Device = match registry.bind(global) {
				Ok(d) => d,
				Err(e) => {
					log::warn!("Failed to bind device {}: {e}", global.id);
					return;
				}
			};
			let id = global.id;
			let is_bluez = props.get("device.api") == Some("bluez5");
			let inner_p = inner.clone();
			let inner_di = inner.clone();
			let listener = device
				.add_listener_local()
				.info(move |info| {
					if is_bluez
						&& let Some(address) =
							info.props().and_then(|p| p.get("api.bluez5.address"))
						&& let Some(dev) = inner_di.borrow_mut().devices.get_mut(&id)
					{
						dev.bluez_address = Some(address.to_ascii_uppercase());
					}
					// The device emits info whenever its profile/routes change
					// (e.g. Astro A50 game<->chat). Re-enumerate routes so the
					// newly-active route index/device gets captured — `subscribe`
					// alone does not reliably deliver it, and a one-shot re-enum on
					// node-add fires too early (before the route settles).
					// A Bluetooth device's routes come and go with the connected
					// profiles, so its input routes are re-read too.
					if let Some(dev) = inner_di.borrow().devices.get(&id) {
						dev.proxy.enum_params(
							0,
							Some(pipewire::spa::param::ParamType::Route),
							0,
							u32::MAX,
						);
						if is_bluez {
							dev.proxy.enum_params(
								0,
								Some(pipewire::spa::param::ParamType::EnumRoute),
								0,
								u32::MAX,
							);
						}
					}
				})
				.param(move |_seq, param_type, _index, _next, pod| {
					use pipewire::spa::param::ParamType;
					let Some(pod) = pod else { return };
					match param_type {
						ParamType::Route => update_device_route(&inner_p, id, pod),
						ParamType::EnumProfile => update_device_profile(&inner_p, id, pod),
						ParamType::EnumRoute => update_device_input_route(&inner_p, id, pod),
						_ => {}
					}
				})
				.register();
			device.subscribe_params(&[pipewire::spa::param::ParamType::Route]);
			device.enum_params(0, Some(pipewire::spa::param::ParamType::Route), 0, u32::MAX);
			if is_bluez {
				for param in [
					pipewire::spa::param::ParamType::EnumProfile,
					pipewire::spa::param::ParamType::EnumRoute,
				] {
					device.enum_params(0, Some(param), 0, u32::MAX);
				}
			}

			inner.borrow_mut().devices.insert(
				id,
				DeviceRef {
					proxy: device,
					routes: HashMap::new(),
					bluez_address: None,
					profiles: HashMap::new(),
					input_routes: HashMap::new(),
					_listener: listener,
				},
			);
		}

		_ => {}
	}

	// Fallback while metadata wiring is pending: if exactly one sink / source
	// exists, treat it as default so volume/mute already work on single-device
	// setups (and Mute Mic knows the current state on the first press).
	{
		let mut b = inner.borrow_mut();
		if b.default_sink_name.is_none() {
			let sinks: Vec<String> = b
				.nodes
				.values()
				.filter(|n| n.is_sink)
				.map(|n| n.name.clone())
				.collect();
			if sinks.len() == 1 {
				b.default_sink_name = Some(sinks[0].clone());
			}
		}
		if b.default_source_name.is_none() {
			let sources: Vec<String> = b
				.nodes
				.values()
				.filter(|n| n.is_source)
				.map(|n| n.name.clone())
				.collect();
			if sources.len() == 1 {
				b.default_source_name = Some(sources[0].clone());
			}
		}
	}
	inner.borrow().publish();
}

fn on_global_remove(inner: &Rc<RefCell<Inner>>, id: u32) {
	{
		let mut b = inner.borrow_mut();
		b.nodes.remove(&id);
		b.devices.remove(&id);
		let gone: Vec<String> = b
			.routable_streams
			.iter()
			.filter(|(_, v)| **v == id)
			.map(|(k, _)| k.clone())
			.collect();
		for name in gone {
			b.routable_streams.remove(&name);
			b.stream_groups.remove(&name);
		}
		b.stream_targets.remove(&id);
		b.client_pids.remove(&id);
		b.publish_streams();
	}
	let b = inner.borrow();
	b.refresh_sinks();
	b.refresh_sources();
	b.refresh_apps();
}

fn on_command(inner: &Rc<RefCell<Inner>>, cmd: Command) {
	log::info!("command {cmd:?}");

	// Commands that don't target the default sink are handled first.
	match &cmd {
		Command::SetDefaultSink(name) => {
			let b = inner.borrow();
			match b._metadata.as_ref() {
				Some((metadata, _)) => {
					let value = serde_json::json!({ "name": name }).to_string();
					// Set the *configured* default (sticky, like `wpctl set-default`)
					// rather than the transient `default.audio.sink`: the latter can be
					// overridden by WirePlumber on its next default-node evaluation (e.g.
					// when another agent has set `default.configured.audio.sink`), so a
					// plain switch would not "stick".
					metadata.set_property(
						0,
						"default.configured.audio.sink",
						Some("Spa:String:JSON"),
						Some(&value),
					);
					log::info!("set configured default sink -> {name}");
				}
				None => log::warn!("No 'default' metadata available; cannot switch sink"),
			}
			return;
		}
		Command::SetStreamTarget { stream, target } => {
			let b = inner.borrow();
			let Some(id) = b.routable_streams.get(stream.as_str()).copied() else {
				log::warn!("No routable stream named '{stream}'; cannot re-target");
				return;
			};
			match b._metadata.as_ref() {
				Some((metadata, _)) => {
					// A bare `node.name`, untyped: the {"name":...} JSON form used for
					// the default.* keys is rejected here and silently drops the target.
					metadata.set_property(id, "target.object", None, Some(target));
					log::info!("stream '{stream}' (node {id}) -> target '{target}'");
				}
				None => log::warn!("No 'default' metadata available; cannot re-target"),
			}
			return;
		}
		Command::AdjustAppVolume(target, delta) => {
			let b = inner.borrow();
			let streams = b.app_streams(target);
			if streams.is_empty() {
				log::warn!("No active streams for {target:?}");
			}
			for n in streams {
				let volume = (n.volume_cubic + delta).clamp(0.0, 1.5);
				set_node_props(&n.proxy, Some(cubic_to_linear(volume)), None);
			}
			return;
		}
		Command::SetAppMute(target, value) => {
			let b = inner.borrow();
			let streams = b.app_streams(target);
			// Toggle the app as a whole: it counts as muted only when every stream
			// is, so one press always flips all its streams together (keeping them
			// in sync rather than each toggling on its own state).
			let currently_muted = !streams.is_empty() && streams.iter().all(|n| n.mute);
			let mute = value.unwrap_or(!currently_muted);
			for n in streams {
				set_node_props(&n.proxy, None, Some(mute));
			}
			return;
		}
		Command::AdjustSinkVolume(name, delta) => {
			let b = inner.borrow();
			match b.sink_id_by_name(name) {
				Some(id) => {
					let target = (b.nodes[&id].volume_cubic + delta).clamp(0.0, 1.5);
					b.apply_node(id, Some(cubic_to_linear(target)), None);
				}
				None => log::warn!("No sink named '{name}'"),
			}
			return;
		}
		Command::SetSinkMute(name, value) => {
			let b = inner.borrow();
			if let Some(id) = b.sink_id_by_name(name) {
				let mute = value.unwrap_or(!b.nodes[&id].mute);
				b.apply_node(id, None, Some(mute));
			} else {
				log::warn!("No sink named '{name}'");
			}
			return;
		}

		// --- Input / source side ---
		Command::SetDefaultSource(name) => {
			let b = inner.borrow();
			match b._metadata.as_ref() {
				Some((metadata, _)) => {
					let value = serde_json::json!({ "name": name }).to_string();
					// The configured default, for the same reason as the sink: WirePlumber
					// reverts a transient `default.audio.source` to the configured one.
					metadata.set_property(
						0,
						"default.configured.audio.source",
						Some("Spa:String:JSON"),
						Some(&value),
					);
					log::info!("set configured default source -> {name}");
					b.wake_headset(name);
				}
				None => log::warn!("No 'default' metadata available; cannot switch source"),
			}
			return;
		}
		Command::AdjustSourceVolume(name, delta) => {
			let b = inner.borrow();
			match b.source_id_by_name(name) {
				Some(id) => {
					let target = (b.nodes[&id].volume_cubic + delta).clamp(0.0, 1.5);
					b.apply_node(id, Some(cubic_to_linear(target)), None);
				}
				None => log::warn!("No source named '{name}'"),
			}
			return;
		}
		Command::SetSourceMute(name, value) => {
			let b = inner.borrow();
			if let Some(id) = b.source_id_by_name(name) {
				let mute = value.unwrap_or(!b.nodes[&id].mute);
				b.apply_node(id, None, Some(mute));
			} else {
				log::warn!("No source named '{name}'");
			}
			return;
		}
		Command::AdjustDefaultSourceVolume(delta) => {
			let b = inner.borrow();
			match b.default_source_id() {
				Some(id) => {
					let target = (b.nodes[&id].volume_cubic + delta).clamp(0.0, 1.5);
					b.apply_node(id, Some(cubic_to_linear(target)), None);
				}
				None => log::warn!("No default source resolved yet; ignoring command"),
			}
			return;
		}
		Command::SetDefaultSourceMute(value) => {
			let b = inner.borrow();
			match b.default_source_id() {
				Some(id) => {
					let mute = value.unwrap_or(!b.nodes[&id].mute);
					b.apply_node(id, None, Some(mute));
				}
				None => log::warn!("No default source resolved yet; ignoring command"),
			}
			return;
		}
		_ => {}
	}

	let b = inner.borrow();
	let Some(id) = b.default_sink_id() else {
		log::warn!("No default sink resolved yet; ignoring command");
		return;
	};
	let node = &b.nodes[&id];

	match cmd {
		Command::AdjustVolume(delta) => {
			let target = (node.volume_cubic + delta).clamp(0.0, 1.5);
			b.apply_node(id, Some(cubic_to_linear(target)), None);
		}
		Command::SetMute(value) => {
			let mute = value.unwrap_or(!node.mute);
			b.apply_node(id, None, Some(mute));
		}
		_ => unreachable!("handled above"),
	}
	// The actual cached volume/mute updates when the Props param event arrives
	// (update_node_from_props), which then re-publishes the snapshot.
}

/// Parse a Props POD coming from a node and cache channelVolumes + mute.
fn update_node_from_props(inner: &Rc<RefCell<Inner>>, id: u32, pod: &pipewire::spa::pod::Pod) {
	use pipewire::spa::pod::Value;
	use pipewire::spa::pod::deserialize::PodDeserializer;

	let Ok((_, value)) = PodDeserializer::deserialize_from::<Value>(pod.as_bytes()) else {
		return;
	};
	let Value::Object(obj) = value else { return };

	let mut linear_avg: Option<f32> = None;
	let mut mute: Option<bool> = None;
	for prop in obj.properties {
		match prop.key {
			pipewire::spa::sys::SPA_PROP_channelVolumes => {
				if let Value::ValueArray(pipewire::spa::pod::ValueArray::Float(vals)) = prop.value
					&& !vals.is_empty()
				{
					linear_avg = Some(vals.iter().sum::<f32>() / vals.len() as f32);
				}
			}
			pipewire::spa::sys::SPA_PROP_mute => {
				if let Value::Bool(m) = prop.value {
					mute = Some(m);
				}
			}
			_ => {}
		}
	}

	let mut b = inner.borrow_mut();
	// A node on a hardware route reports mute=false in its Props while the route
	// is muted: trust the route, and re-read it so changes made here still land.
	if let Some((dev, _, _)) = b.nodes.get(&id).and_then(|n| b.route_of(n)) {
		dev.proxy
			.enum_params(0, Some(pipewire::spa::param::ParamType::Route), 0, u32::MAX);
	} else if let Some(n) = b.nodes.get_mut(&id) {
		if let Some(l) = linear_avg {
			n.volume_cubic = linear_to_cubic(l);
		}
		if let Some(m) = mute {
			n.set_mute(m, "props");
		}
	}
	drop(b);
	let b = inner.borrow();
	b.refresh_sinks();
	b.refresh_sources();
	b.refresh_apps();
	b.publish();
}

/// Parse a Route POD from a device and cache (index, channels) by route device.
fn update_device_route(inner: &Rc<RefCell<Inner>>, dev_id: u32, pod: &pipewire::spa::pod::Pod) {
	use pipewire::spa::pod::deserialize::PodDeserializer;
	use pipewire::spa::pod::{Value, ValueArray};

	let Ok((_, value)) = PodDeserializer::deserialize_from::<Value>(pod.as_bytes()) else {
		return;
	};
	let Value::Object(obj) = value else { return };

	let mut index: Option<i32> = None;
	let mut route_device: Option<i32> = None;
	let mut channels: usize = 2;
	let mut linear_avg: Option<f32> = None;
	let mut mute: Option<bool> = None;
	for prop in obj.properties {
		match prop.key {
			pipewire::spa::sys::SPA_PARAM_ROUTE_index => {
				if let Value::Int(i) = prop.value {
					index = Some(i);
				}
			}
			pipewire::spa::sys::SPA_PARAM_ROUTE_device => {
				if let Value::Int(d) = prop.value {
					route_device = Some(d);
				}
			}
			pipewire::spa::sys::SPA_PARAM_ROUTE_props => {
				if let Value::Object(p) = prop.value {
					for pp in p.properties {
						match pp.key {
							pipewire::spa::sys::SPA_PROP_channelVolumes => {
								if let Value::ValueArray(ValueArray::Float(v)) = pp.value
									&& !v.is_empty()
								{
									channels = v.len();
									linear_avg = Some(v.iter().sum::<f32>() / v.len() as f32);
								}
							}
							pipewire::spa::sys::SPA_PROP_mute => {
								if let Value::Bool(m) = pp.value {
									mute = Some(m);
								}
							}
							_ => {}
						}
					}
				}
			}
			_ => {}
		}
	}

	let (Some(index), Some(route_device)) = (index, route_device) else {
		return;
	};

	let mut b = inner.borrow_mut();
	let Some(dev) = b.devices.get_mut(&dev_id) else {
		return;
	};
	dev.routes
		.insert(route_device, RouteInfo { index, channels });

	// Propagate an externally-changed hardware volume/mute (wpctl, pavucontrol,
	// media keys…) to the node(s) sitting on this route. Route-controlled devices
	// don't reliably mirror the route into their node Props, so without this the
	// plugin would never see out-of-band changes to a hardware device's volume.
	let mut changed = false;
	for n in b.nodes.values_mut() {
		if n.device_id == Some(dev_id) && n.route_device == Some(route_device) {
			if let Some(l) = linear_avg {
				n.volume_cubic = linear_to_cubic(l);
				changed = true;
			}
			if let Some(m) = mute {
				n.set_mute(m, "route");
				changed = true;
			}
		}
	}
	drop(b);

	if changed {
		let b = inner.borrow();
		b.refresh_sinks();
		b.refresh_sources();
		b.publish();
	}
}

/// Parse an `EnumProfile` POD from a device and cache the profile's priority
/// and availability by index.
fn update_device_profile(inner: &Rc<RefCell<Inner>>, dev_id: u32, pod: &pipewire::spa::pod::Pod) {
	use pipewire::spa::pod::Value;
	use pipewire::spa::pod::deserialize::PodDeserializer;
	use pipewire::spa::sys;

	let Ok((_, Value::Object(obj))) = PodDeserializer::deserialize_from::<Value>(pod.as_bytes())
	else {
		return;
	};
	let mut index = None;
	let mut priority = 0;
	let mut available = true;
	for prop in obj.properties {
		match (prop.key, prop.value) {
			(sys::SPA_PARAM_PROFILE_index, Value::Int(i)) => index = Some(i),
			(sys::SPA_PARAM_PROFILE_priority, Value::Int(p)) => priority = p,
			(sys::SPA_PARAM_PROFILE_available, Value::Id(a)) => {
				available = a.0 != sys::SPA_PARAM_AVAILABILITY_no;
			}
			_ => {}
		}
	}
	if let Some(index) = index
		&& let Some(dev) = inner.borrow_mut().devices.get_mut(&dev_id)
	{
		dev.profiles.insert(
			index,
			ProfileInfo {
				priority,
				available,
			},
		);
	}
}

/// Parse an `EnumRoute` POD from a device and cache, for an available input
/// route, the profiles it works in.
fn update_device_input_route(
	inner: &Rc<RefCell<Inner>>,
	dev_id: u32,
	pod: &pipewire::spa::pod::Pod,
) {
	use pipewire::spa::pod::deserialize::PodDeserializer;
	use pipewire::spa::pod::{Value, ValueArray};
	use pipewire::spa::sys;

	let Ok((_, Value::Object(obj))) = PodDeserializer::deserialize_from::<Value>(pod.as_bytes())
	else {
		return;
	};
	let mut index = None;
	let mut input = false;
	let mut available = true;
	let mut profiles = Vec::new();
	for prop in obj.properties {
		match (prop.key, prop.value) {
			(sys::SPA_PARAM_ROUTE_index, Value::Int(i)) => index = Some(i),
			(sys::SPA_PARAM_ROUTE_direction, Value::Id(d)) => {
				input = d.0 == sys::SPA_DIRECTION_INPUT;
			}
			(sys::SPA_PARAM_ROUTE_available, Value::Id(a)) => {
				available = a.0 != sys::SPA_PARAM_AVAILABILITY_no;
			}
			(sys::SPA_PARAM_ROUTE_profiles, Value::ValueArray(ValueArray::Int(p))) => profiles = p,
			_ => {}
		}
	}
	let Some(index) = index else { return };
	let mut b = inner.borrow_mut();
	let Some(dev) = b.devices.get_mut(&dev_id) else {
		return;
	};
	if input && available {
		dev.input_routes.insert(index, profiles);
	} else {
		dev.input_routes.remove(&index);
	}
}

/// The Steam game an application stream belongs to, found from its process, and
/// its name cached on first sight: the manifest's, else the application's own
/// (a non-Steam shortcut has no manifest). `props` are the node's full props:
/// a stream relayed by `pipewire-pulse` names its process there, though not in
/// its registry global; a native client's comes from the client, whose
/// `pipewire.sec.pid` is the PulseAudio server's for a relayed one.
fn steam_game(
	inner: &Rc<RefCell<Inner>>,
	props: &pipewire::spa::utils::dict::DictRef,
) -> Option<u64> {
	let app_name = props.get("application.name");
	let pid = match props.get("application.process.id") {
		Some(pid) => pid.parse().ok()?,
		None => {
			let client = props.get("client.id")?.parse().ok()?;
			*inner.borrow().client_pids.get(&client)?
		}
	};
	let game = crate::steam::game_id(pid)?;
	inner
		.borrow_mut()
		.steam_names
		.entry(game)
		.or_insert_with(|| {
			let name = crate::steam::game_name(game)
				.or_else(|| app_name.map(|a| a.strip_suffix(".exe").unwrap_or(a).to_owned()))
				.unwrap_or_default();
			log::info!("Steam game {game} '{name}' is playing");
			name
		});
	Some(game)
}

/// Whether `media_class` is `class` or one of its subclasses, such as
/// `Audio/Source/Virtual` for `Audio/Source`. `Internal` nodes are left out:
/// WirePlumber hides them behind a node of its own, such as the raw input of a
/// Bluetooth headset behind its standing microphone.
fn is_class(media_class: &str, class: &str) -> bool {
	media_class
		.strip_prefix(class)
		.is_some_and(|rest| rest.is_empty() || (rest.starts_with('/') && rest != "/Internal"))
}

/// PipeWire `channelVolumes` are linear; the user-facing scale is cubic.
fn cubic_to_linear(cubic: f32) -> f32 {
	cubic.powi(3)
}
fn linear_to_cubic(linear: f32) -> f32 {
	linear.cbrt()
}

#[cfg(test)]
mod tests {
	use super::is_class;

	#[test]
	fn virtual_devices_count_as_their_class() {
		assert!(is_class("Audio/Source", "Audio/Source"));
		assert!(is_class("Audio/Source/Virtual", "Audio/Source"));
		assert!(is_class("Audio/Sink/Virtual", "Audio/Sink"));
		assert!(!is_class("Audio/SourceX", "Audio/Source"));
		assert!(!is_class("Audio/Sink", "Audio/Source"));
		assert!(!is_class("Stream/Input/Audio", "Audio/Source"));
	}

	#[test]
	fn internal_nodes_are_not_devices() {
		assert!(!is_class("Audio/Source/Internal", "Audio/Source"));
		assert!(!is_class("Stream/Input/Audio/Internal", "Audio/Source"));
	}
}
