//! The wired network: a W5500, which the proxy drives over SPI.
//!
//! The W5500 only carries the frames: addresses, sockets and the answers to names are those of
//! ESP-IDF, as they would be over any other interface. The driver notices by itself a cable that
//! is pulled out or put back, and asks for an address again.

use core::ptr::NonNull;
use std::net::Ipv4Addr;
use std::sync::{Condvar, Mutex};
use std::time::Duration;

use esp_idf_svc::eth::{EspEth, EthDriver, EthEvent, SpiEth, SpiEthChipset};
use esp_idf_svc::eventloop::{EspSubscription, EspSystemEventLoop, System};
use esp_idf_svc::hal::gpio::{InputPin, OutputPin};
use esp_idf_svc::hal::spi::{config::DriverConfig, Dma, SpiAnyPins, SpiDriver};
use esp_idf_svc::hal::units::FromValueType;
use esp_idf_svc::netif::IpEvent;
use esp_idf_svc::sys::{self, esp, EspError};
use log::{info, warn};

/// The clock of the SPI bus. The W5500 is guaranteed up to 33 MHz; this leaves room for jumper
/// wires, and is over ten times what the audio takes.
const SPI_MHZ: u32 = 20;
/// The longest transfer on the bus: a whole Ethernet frame fits.
const LONGEST_TRANSFER: usize = 4092;
/// How long the proxy waits for an address before it says again what it is waiting for.
const REMINDER: Duration = Duration::from_secs(30);

/// Wakes who waits for the network whenever the cable or the address changes.
static CHANGED: (Mutex<()>, Condvar) = (Mutex::new(()), Condvar::new());

fn changed() {
    let _waiting = CHANGED.0.lock().unwrap();
    CHANGED.1.notify_all();
}

/// The pins that the W5500 is wired to.
pub struct Wiring<Sclk, Miso, Mosi, Cs, Int, Rst> {
    pub sclk: Sclk,
    pub miso: Miso,
    pub mosi: Mosi,
    pub cs: Cs,
    pub int: Int,
    pub rst: Rst,
}

/// The wired network, for as long as this is kept.
pub struct Ethernet {
    eth: EspEth<'static, SpiEth<SpiDriver<'static>>>,
    _eth_events: EspSubscription<'static, System>,
    _ip_events: EspSubscription<'static, System>,
}

impl Ethernet {
    /// Starts the W5500. Fails when none answers at these pins.
    pub fn start(
        spi: impl SpiAnyPins + 'static,
        pins: Wiring<
            impl OutputPin + 'static,
            impl InputPin + 'static,
            impl OutputPin + 'static,
            impl OutputPin + 'static,
            impl InputPin + 'static,
            impl OutputPin + 'static,
        >,
        events: EspSystemEventLoop,
    ) -> Result<Self, EspError> {
        let bus = SpiDriver::new(
            spi,
            pins.sclk,
            pins.mosi,
            Some(pins.miso),
            &DriverConfig::new().dma(Dma::Auto(LONGEST_TRANSFER)),
        )?;
        // The W5500 has no address of its own: it takes the one the ESP32 keeps for Ethernet.
        let mut mac = [0; 6];
        esp!(unsafe { sys::esp_read_mac(mac.as_mut_ptr(), sys::esp_mac_type_t_ESP_MAC_ETH) })?;
        let driver = EthDriver::new_spi(
            bus,
            pins.int,
            Some(pins.cs),
            Some(pins.rst),
            SpiEthChipset::W5500,
            SPI_MHZ.MHz().into(),
            Some(&mac),
            None,
            events.clone(),
        )?;
        let mut eth = EspEth::wrap(driver)?;

        let eth_events = events.subscribe::<EthEvent, _>(|event| {
            match event {
                EthEvent::Connected(_) => info!("Ethernet cable connected"),
                EthEvent::Disconnected(_) => warn!("Ethernet cable disconnected"),
                _ => {}
            }
            changed();
        })?;
        let ip_events = events.subscribe::<IpEvent, _>(|event| {
            if let IpEvent::DhcpIpAssigned(assignment) = event {
                ensure_link_local(assignment.netif_handle());
            }
            changed();
        })?;
        eth.start()?;

        Ok(Self {
            eth,
            _eth_events: eth_events,
            _ip_events: ip_events,
        })
    }

    /// Waits for an address, for as long as it takes: the cable may be put in later, and the
    /// router may start after the proxy, as after a power cut.
    pub fn wait_for_address(&self) -> Result<Ipv4Addr, EspError> {
        let mut waiting = CHANGED.0.lock().unwrap();
        loop {
            if let Some(address) = address() {
                return Ok(address);
            }
            let (woken, late) = CHANGED.1.wait_timeout(waiting, REMINDER).unwrap();
            waiting = woken;
            if late.timed_out() {
                if self.eth.is_connected()? {
                    warn!("Still waiting for an address: does the network have a DHCP server?");
                } else {
                    warn!("Still waiting for an Ethernet cable");
                }
            }
        }
    }

    /// The index of the network interface, which name questions leave from.
    pub fn index(&self) -> u32 {
        self.eth.netif().get_index()
    }
}

/// The IPv4 address of the proxy, while it has one.
pub fn address() -> Option<Ipv4Addr> {
    let netif = NonNull::new(unsafe { sys::esp_netif_get_handle_from_ifkey(c"ETH_DEF".as_ptr()) })?;
    let mut assigned = sys::esp_netif_ip_info_t::default();
    esp!(unsafe { sys::esp_netif_get_ip_info(netif.as_ptr(), &mut assigned) }).ok()?;
    let address = Ipv4Addr::from(assigned.ip.addr.to_ne_bytes());
    (!address.is_unspecified()).then_some(address)
}

/// Gives the interface the IPv6 link-local address that name questions leave from. ESP-IDF
/// removes it at every disconnection, and creates one only on an interface that is up.
fn ensure_link_local(netif: *mut sys::esp_netif_t) {
    let mut address = sys::esp_ip6_addr_t::default();
    if unsafe { sys::esp_netif_get_ip6_linklocal(netif, &mut address) } == sys::ESP_OK {
        return;
    }
    if let Err(error) = esp!(unsafe { sys::esp_netif_create_ip6_linklocal(netif) }) {
        warn!("No IPv6 link-local address: {error}");
    }
}
