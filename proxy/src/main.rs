//! A Bluetooth speaker that plays on an AirPlay receiver.
//!
//! The audio a source sends over Bluetooth (A2DP) leaves over Ethernet for an AirPlay receiver
//! (RAOP). The time that takes is fixed, and the proxy reports it to the source when the stream
//! opens: a source that honors delay reports holds its video back by as much.

mod ethernet;
mod settings;
mod volume;
mod web;

use core::ptr;
use std::error::Error;
use std::net::{SocketAddr, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use std::thread;
use std::time::Duration;

use delay_line::{DelayLine, Pulled};
use esp_idf_svc::bt::a2dp::{A2dpEvent, AudioStatus, ConnectionStatus, EspA2dp, Sink};
use esp_idf_svc::bt::gap::{DiscoveryMode, EspGap};
use esp_idf_svc::bt::{reduce_bt_memory, BtClassic, BtDriver};
use esp_idf_svc::eventloop::EspSystemEventLoop;
use esp_idf_svc::hal::peripherals::Peripherals;
use esp_idf_svc::hal::task::thread::{MallocCap, ThreadSpawnConfiguration};
use esp_idf_svc::log::EspLogger;
use esp_idf_svc::nvs::EspDefaultNvsPartition;
use esp_idf_svc::sys::{self, esp, EspError};
use log::{error, info, warn};
use raop::{Sender, FRAMES_PER_PACKET, FRAME_BYTES, SAMPLE_RATE};

/// The service that AirPlay receivers offer on the local network.
const RAOP: &str = "_raop._tcp.local";

/// What ESP-IDF attributes to receiving and decoding the stream: its default delay report.
const STACK_DELAY: Duration = Duration::from_millis(120);
/// Audio held between Bluetooth and AirPlay, to cover the waits between the bursts in which
/// Bluetooth delivers it. With 80 ms the stream ran dry several times a minute.
const BUFFERED: Duration = Duration::from_millis(200);
/// Audio taken beyond that before any is discarded.
const SLACK: Duration = Duration::from_millis(200);
/// Frames the held audio is off when the delay line drops or repeats a frame about twice a
/// second. Nearer to the delay it does so more seldom, farther more often.
const TOLERANCE: usize = 480;
/// The latency asked of the receiver, in frames: a quarter of a second for the packets that
/// arrive late or have to be sent again.
const AIRPLAY_LATENCY: i32 = 11_025;
/// When a HomePod mini plays a frame sent with that latency: 547 ms as measured from a computer,
/// less the 75 ms by which the sound then came before the lips with this board.
const AIRPLAY_DELAY: Duration = Duration::from_millis(472);
/// The delay reported to the source: everything between its sending a frame and the sound.
const PLAYBACK_DELAY: Duration =
    Duration::from_millis((STACK_DELAY.as_millis() + BUFFERED.as_millis() + AIRPLAY_DELAY.as_millis()) as u64);
const RETRY_DELAY: Duration = Duration::from_secs(2);
/// How long the proxy waits before it starts over when the W5500 does not answer.
const RESTART_DELAY: Duration = Duration::from_secs(10);
/// How long the local network is asked for the address of the receiver.
const LOOKUP_PATIENCE: Duration = Duration::from_secs(3);
/// Packets between two lines of the log on how the relay is doing: about ten seconds.
const REPORT_PACKETS: u32 = 10 * SAMPLE_RATE / FRAMES_PER_PACKET as u32;

struct Stream {
    line: Mutex<DelayLine>,
    /// Whether the source sends two channels. One channel plays on both.
    stereo: AtomicBool,
    /// Whether the source sends at the sample rate of AirPlay.
    playable: AtomicBool,
    discarded: AtomicU32,
    /// When audio last arrived, as `uptime_ms`. Zero while nothing plays.
    arrived: AtomicU32,
    /// The longest wait between two arrivals, in milliseconds, since it was last reported.
    longest_wait: AtomicU32,
}

impl Stream {
    fn new() -> Self {
        let mut line = DelayLine::new(FRAME_BYTES, frames(BUFFERED + SLACK));
        line.set_delay(frames(BUFFERED), TOLERANCE);
        Self {
            line: Mutex::new(line),
            stereo: AtomicBool::new(true),
            playable: AtomicBool::new(true),
            discarded: AtomicU32::new(0),
            arrived: AtomicU32::new(0),
            longest_wait: AtomicU32::new(0),
        }
    }

    fn clear(&self) {
        self.line.lock().unwrap().clear();
        self.arrived.store(0, Ordering::Relaxed);
    }
}

/// The internal memory that is free, and the largest piece of it, in bytes. Thread stacks come
/// from it.
fn internal_memory() -> (usize, usize) {
    unsafe {
        (
            sys::heap_caps_get_free_size(sys::MALLOC_CAP_INTERNAL),
            sys::heap_caps_get_largest_free_block(sys::MALLOC_CAP_INTERNAL),
        )
    }
}

/// Makes the threads that this thread starts from now on take their stacks from external RAM,
/// or from internal RAM again. Only a thread that never writes to flash may have its stack in
/// external RAM.
fn stacks_in_external_ram(external: bool) -> Result<(), EspError> {
    let stacks = if external {
        MallocCap::Spiram | MallocCap::Cap8bit
    } else {
        MallocCap::Internal | MallocCap::Cap8bit
    };
    ThreadSpawnConfiguration {
        stack_alloc_caps: stacks,
        ..Default::default()
    }
    .set()
}

/// Milliseconds since the firmware started, never zero.
fn uptime_ms() -> u32 {
    ((unsafe { sys::esp_timer_get_time() } / 1000) as u32).max(1)
}

fn frames(duration: Duration) -> usize {
    (duration.as_micros() * SAMPLE_RATE as u128 / 1_000_000) as usize
}

fn on_event(
    stream: &Stream,
    playing: &mpsc::Sender<bool>,
    converted: &mut Vec<u8>,
    event: A2dpEvent,
) {
    match event {
        A2dpEvent::SinkData(pcm) => {
            if !stream.playable.load(Ordering::Relaxed) {
                return;
            }
            let now = uptime_ms();
            let before = stream.arrived.swap(now, Ordering::Relaxed);
            if before != 0 {
                stream
                    .longest_wait
                    .fetch_max(now.wrapping_sub(before), Ordering::Relaxed);
            }
            let audio = if stream.stereo.load(Ordering::Relaxed) {
                pcm
            } else {
                converted.clear();
                converted.extend(
                    pcm.as_chunks::<2>()
                        .0
                        .iter()
                        .flat_map(|sample| [sample[0], sample[1], sample[0], sample[1]]),
                );
                converted.as_slice()
            };
            let discarded = stream.line.lock().unwrap().push(audio);
            if discarded > 0 {
                stream
                    .discarded
                    .fetch_add(discarded as u32, Ordering::Relaxed);
            }
        }
        A2dpEvent::SinkServiceCapabilitiesConfigured(capabilities) => {
            if capabilities & sys::ESP_A2D_PSC_DELAY_RPT as u16 != 0 {
                info!("The source enabled delay reports");
            } else {
                warn!("The source did not enable delay reports");
            }
        }
        A2dpEvent::AudioCodecConfigured { codec, .. } => {
            let playable = codec.bitrate() == Some(SAMPLE_RATE);
            if !playable {
                error!("Only streams at {SAMPLE_RATE} Hz play: {codec:?}");
            }
            stream.playable.store(playable, Ordering::Relaxed);
            stream
                .stereo
                .store(codec.stereo() != Some(false), Ordering::Relaxed);
        }
        A2dpEvent::AudioState { status, .. } => {
            let _ = playing.send(status == AudioStatus::Started);
        }
        A2dpEvent::ConnectionState {
            status: ConnectionStatus::Disconnected,
            ..
        } => {
            let _ = playing.send(false);
        }
        _ => {}
    }
}

/// Whether the source stopped playing, going by its latest word.
fn stopped(playing: &Receiver<bool>) -> bool {
    let mut stopped = false;
    loop {
        match playing.try_recv() {
            Ok(playing) => stopped = !playing,
            Err(TryRecvError::Empty) => return stopped,
            Err(TryRecvError::Disconnected) => return true,
        }
    }
}

/// The address of the receiver: the one the user chose, which is asked of the local network by
/// the name of its service, or else the one built into the firmware, whose `.local` name is asked
/// of the local network. `interface` is the index of the network interface the questions leave
/// from.
fn receiver(interface: u32) -> Result<SocketAddr, Box<dyn Error>> {
    if let Some(chosen) = settings::receiver() {
        let found = mdns::find(RAOP, &chosen, interface, LOOKUP_PATIENCE)?;
        let address = match found.address {
            Some(address) => address,
            None => mdns::resolve(&found.host, interface, LOOKUP_PATIENCE)?,
        };
        return Ok(SocketAddr::from((address, found.port)));
    }
    let built_in = settings::built_in_receiver().ok_or("no receiver was chosen")?;
    match built_in.rsplit_once(':') {
        Some((host, port)) if host.ends_with(".local") => {
            let address = mdns::resolve(host, interface, LOOKUP_PATIENCE)?;
            Ok(SocketAddr::from((address, port.parse::<u16>()?)))
        }
        _ => built_in
            .to_socket_addrs()?
            .find(|address| address.is_ipv4())
            .ok_or_else(|| "the receiver has no IPv4 address".into()),
    }
}

/// Sends what the source plays to the receiver, until the source stops or the user chooses
/// another receiver. Returns whether the source still plays.
fn play(
    stream: &Stream,
    playing: &Receiver<bool>,
    interface: u32,
    log: &mpsc::Sender<String>,
) -> Result<bool, Box<dyn Error>> {
    // The console takes tens of milliseconds for a line, in which no packet would leave: while
    // the audio is relayed, the lines go to the thread that writes them.
    let tell = |line: String| {
        let _ = log.send(line);
    };
    let chosen = settings::receiver_changes();
    let receiver = receiver(interface)?;
    let mut sender = Sender::connect(receiver, AIRPLAY_LATENCY)?;
    let (free, largest) = internal_memory();
    info!(
        "Playing on {receiver}, which reports {} frames of latency. Internal memory: {free} \
         bytes free, the largest piece {largest}",
        sender.receiver_latency()
    );

    // The audio that arrived while the session opened is late.
    stream.clear();
    stream.longest_wait.store(0, Ordering::Relaxed);
    let mut discarded = stream.discarded.load(Ordering::Relaxed);
    let (mut dropped, mut repeated) = {
        let line = stream.line.lock().unwrap();
        (line.dropped(), line.repeated())
    };
    let mut fallen_behind = 0;
    let mut tone = tone::Tone::new(SAMPLE_RATE);
    let mut tone_set = None;
    // The time the equalizer and the loudness correction took since the last report.
    let mut shaped = Duration::ZERO;
    let mut packet = [0; FRAMES_PER_PACKET * FRAME_BYTES];
    let mut packets = 0;

    let mut still_plays = false;
    while !stopped(playing) {
        if settings::receiver_changes() != chosen {
            still_plays = true;
            break;
        }
        // The loudness correction follows the volume: a source that sets none plays at full.
        let asked_volume = volume::asked();
        let tone_now = (settings::tone_changes(), asked_volume);
        if tone_set != Some(tone_now) {
            let share = asked_volume.map_or(1.0, |volume| f32::from(volume) / f32::from(volume::LOUDEST));
            tone.set(settings::tone(), share);
            tone_set = Some(tone_now);
            // The correction lowers the whole to make room for the bass it raises: the receiver
            // plays louder by as much, so that only the bass changes.
            match asked_volume {
                Some(0) => sender.set_volume(volume::decibel(0))?,
                Some(volume) => sender.set_volume((volume::decibel(volume) + tone.room()).min(0.0))?,
                None => {}
            }
        }

        if stream.line.lock().unwrap().pull(&mut packet, 0) == Pulled::Stalled {
            tell("The stream stalled: playback restarts from silence".to_owned());
        }
        let shaping = Instant::now();
        tone.process(&mut packet);
        shaped += shaping.elapsed();
        sender.send(&packet)?;

        let total = stream.discarded.load(Ordering::Relaxed);
        if total != discarded {
            tell(format!(
                "Discarded {} frames that did not fit the delay line",
                total.wrapping_sub(discarded)
            ));
            discarded = total;
        }
        if sender.fallen_behind() != fallen_behind {
            tell("The relay fell behind: playback goes on after a gap".to_owned());
            fallen_behind = sender.fallen_behind();
        }

        packets += 1;
        if packets % REPORT_PACKETS == 0 {
            let (now_dropped, now_repeated) = {
                let line = stream.line.lock().unwrap();
                (line.dropped(), line.repeated())
            };
            let (timing_requests, timing_spread) = sender.timing_requests();
            tell(format!(
                "In ten seconds: longest wait for Bluetooth audio {} ms, latest packet {} ms \
                 late, {} frames dropped and {} repeated to follow the source's clock, {} \
                 timing requests of the receiver, the slowest {} ms slower to arrive than the \
                 quickest, {} ms spent shaping the sound. In the session: {} \
                 packets sent again, {} lost to full network buffers, {} gaps",
                stream.longest_wait.swap(0, Ordering::Relaxed),
                sender.longest_delay().as_millis(),
                now_dropped.wrapping_sub(dropped),
                now_repeated.wrapping_sub(repeated),
                timing_requests,
                timing_spread.as_millis(),
                core::mem::take(&mut shaped).as_millis(),
                sender.retransmitted(),
                sender.dropped(),
                fallen_behind
            ));
            (dropped, repeated) = (now_dropped, now_repeated);
        }
    }

    if still_plays {
        info!("Another receiver was chosen");
    } else {
        info!("The source stopped");
    }
    stream.clear();
    sender.close()?;
    Ok(still_plays)
}

/// Opens an AirPlay session whenever the source plays.
fn relay(stream: &Stream, playing: &Receiver<bool>, interface: u32) {
    // An AirPlay session starts two threads, which answer the receiver over the network.
    if let Err(error) = stacks_in_external_ram(true) {
        warn!("The threads of a session take their stacks from internal memory: {error}");
    }
    let (log, lines) = mpsc::channel::<String>();
    thread::Builder::new()
        .name("log".into())
        .stack_size(4096)
        .spawn(move || {
            for line in lines {
                info!("{line}");
            }
        })
        .expect("Failed to start the log thread");

    while let Ok(started) = playing.recv() {
        if !started {
            continue;
        }
        loop {
            match play(stream, playing, interface, &log) {
                Ok(true) => {}
                Ok(false) => break,
                Err(error) => {
                    let (free, largest) = internal_memory();
                    error!(
                        "The AirPlay session failed: {error}. Internal memory: {free} bytes \
                         free, the largest piece {largest}"
                    );
                    thread::sleep(RETRY_DELAY);
                    if stopped(playing) {
                        break;
                    }
                }
            }
        }
    }
}

fn main() -> Result<(), EspError> {
    sys::link_patches();
    EspLogger::initialize_default();

    let peripherals = Peripherals::take()?;
    let events = EspSystemEventLoop::take()?;
    let nvs = EspDefaultNvsPartition::take()?;
    settings::load(nvs.clone())?;
    // Bluetooth has the radio to itself: the Wi-Fi is never started.
    let (_, mut bluetooth_modem) = peripherals.modem.split();
    let pins = peripherals.pins;

    // Where the W5500 is wired. SCLK, MISO, MOSI and CS are the pins of this SPI bus that do not
    // pass through the GPIO matrix; INT and RST may be any free pin. GPIO 16 and 17 are not free:
    // the external RAM of the WROVER module uses them.
    let wiring = ethernet::Wiring {
        sclk: pins.gpio18,
        miso: pins.gpio19,
        mosi: pins.gpio23,
        cs: pins.gpio5,
        int: pins.gpio26,
        rst: pins.gpio27,
    };
    let network = match ethernet::Ethernet::start(peripherals.spi3, wiring, events) {
        Ok(network) => network,
        Err(error) => {
            error!("The W5500 did not start: {error}. Check its wiring and its 3.3 V supply");
            thread::sleep(RESTART_DELAY);
            unsafe { sys::esp_restart() };
        }
    };
    info!("Waiting for an address on the wired network");
    let address = network.wait_for_address()?;
    let interface = network.index();

    let host = format!("{}.local", mdns::host_name(&settings::name()));
    info!("The settings are at http://{host} and http://{address}");
    stacks_in_external_ram(true)?;
    thread::Builder::new()
        .name("names".into())
        .stack_size(4096)
        .spawn(move || {
            let Err(error) = mdns::answer_for(&host, ethernet::address);
            error!("The proxy no longer answers to its name: {error}");
        })
        .expect("Failed to start the name thread");
    stacks_in_external_ram(false)?;

    let stream = Arc::new(Stream::new());
    let (playing, played) = mpsc::channel();

    let relayed = stream.clone();
    thread::Builder::new()
        .name("relay".into())
        .stack_size(12288)
        .spawn(move || relay(&relayed, &played, interface))
        .expect("Failed to start the relay thread");

    reduce_bt_memory(unsafe { bluetooth_modem.reborrow() })?;
    let bt = BtDriver::<BtClassic>::new(bluetooth_modem, Some(nvs))?;

    let gap = EspGap::<BtClassic, &BtDriver<'_, BtClassic>>::new(&bt)?;
    gap.set_device_name(&settings::name())?;
    // A speaker has neither a display nor keys: the source pairs without asking for a code.
    let io_capability = sys::ESP_BT_IO_CAP_NONE as sys::esp_bt_io_cap_t;
    esp!(unsafe {
        sys::esp_bt_gap_set_security_param(
            sys::esp_bt_sp_param_t_ESP_BT_SP_IOCAP_MODE,
            ptr::from_ref(&io_capability).cast_mut().cast(),
            1,
        )
    })?;

    volume::listen()?;
    let a2dp = EspA2dp::<BtClassic, &BtDriver<'_, BtClassic>, Sink>::new_sink(&bt)?;
    let mut converted = Vec::new();
    a2dp.subscribe(move |event| {
        on_event(&stream, &playing, &mut converted, event);
        0
    })?;
    // What the listener trims is far smaller than the delay.
    let trimmed = PLAYBACK_DELAY.as_millis() as i64 + i64::from(settings::sync());
    let delay = Duration::from_millis(trimmed as u64);
    info!("Reporting a delay of {delay:?}");
    a2dp.set_delay(delay)?;

    gap.set_scan_mode(true, DiscoveryMode::Discoverable)?;

    // The page is served here, on the stack that set everything up: internal memory is short,
    // and the threads of an AirPlay session need what a thread of its own would take.
    let Err(error) = web::serve(interface);
    error!("The settings page stopped: {error}");
    Err(EspError::from_infallible::<{ sys::ESP_FAIL }>())
}
