# AirPlay Proxy

**Play any Bluetooth source on your AirPlay speakers, with an ESP32 that costs a few euros.**

Your projector, TV or turntable only speaks Bluetooth. Your HomePod only speaks AirPlay. AirPlay Proxy sits between them: the source sees an ordinary Bluetooth speaker, and the sound comes out of the HomePod, in sync with the picture.

No app, no account, no cloud. Flash the board, plug in the network cable, pick your speaker from a web page, pair, play.

## Features

- **Bluetooth to AirPlay**, with uncompressed audio all the way.
- **Lip sync.** The proxy tells the source exactly how late the sound is, and the source delays the picture to match. Films and series stay in sync; you can fine-tune it in 5 ms steps.
- **Volume from the source.** The volume buttons of your projector or TV control the HomePod.
- **Wired to the network.** A W5500 module carries the audio over Ethernet, and Bluetooth has the radio of the board to itself.
- **Nothing to set up on the network.** Plug in the cable; the address comes from your router.
- **A web page for everything**, at `http://airplay-proxy.local`: name, AirPlay speaker, sound. Switch speaker while music plays and the sound follows.
- **10-band equalizer.** It only cuts, so it never distorts and never eats your volume: all sliders at the top is the original sound.
- **Loudness**, like the button on a 1980s hi-fi amplifier: more bass and more treble.
- **Remembers everything** across restarts and reconnects by itself if the network drops.

## Tested with

| | |
|---|---|
| Sources | Magcubic HY320Pro projector (Android 14), iPhone, iPad and other Bluetooth devices |
| Speaker | HomePod mini |
| Board | ESP32-WROVER-E, 16 MB flash, 8 MB PSRAM |

It works with AirPlay speakers that accept a classic AirPlay stream without pairing, as the HomePod mini does.

Lip sync relies on the source honoring Bluetooth delay reports, as Android does. With a source that ignores them the picture runs about 0.8 s ahead of the sound: fine for music, not for films.

This version, with Ethernet in place of Wi-Fi, compiles but has **not been tried on a board yet**. The table is that of the Wi-Fi version it comes from.

## Hardware

You need an **ESP32-WROVER-E** board: an original ESP32 with PSRAM and at least 4 MB of flash, and a **W5500** Ethernet module.

Boards that carry it:

- Waveshare ESP32 development boards with the WROVER-E module (the one used here)
- Espressif ESP32-DevKitC-VE
- Espressif ESP32-DevKitC-VIE, with a connector for an external antenna
- LILYGO T7 V1.5
- Freenove ESP32-WROVER

What does **not** work:

- ESP32-S2, S3, C3, C6, H2: they have no Bluetooth Classic, which is what carries audio.
- ESP32-WROOM modules: they have no PSRAM.

### Wiring the W5500

| W5500 | ESP32 |
|---|---|
| SCLK / SCK | GPIO 18 |
| MISO / SO | GPIO 19 |
| MOSI / SI | GPIO 23 |
| CS / SCS | GPIO 5 |
| INT | GPIO 26 |
| RST | GPIO 27 |
| 3.3 V | 3V3 |
| GND | GND |

- INT is required.
- The module draws well over 100 mA. If the board resets or the link comes and goes, give the module a 3.3 V supply of its own, with the grounds joined.
- Keep the wires short, 10 cm or so: the bus runs at 20 MHz. With longer ones, lower `SPI_MHZ` in `proxy/src/ethernet.rs`.
- The pins are set in `main()` in `proxy/src/main.rs`. Do not use GPIO 6 to 11 (flash), 16 and 17 (external RAM of the WROVER), or 34 to 39 for anything but MISO and INT: those are inputs only.

The speaker stays on Wi-Fi. It has to be on the same network as the proxy: a guest network, a VLAN, or a router that isolates its Wi-Fi from its cables keeps the two apart.

A tip on placement: keep the antenna end of the board clear of metal, of your hand and of the W5500 module. For a case, use PETG rather than PLA: the board runs warm.

## Install

### Ready-made firmware

Download `airplay-proxy.bin` from the [releases](../../releases), once this fork has one with Ethernet, and write it with [espflash](https://github.com/esp-rs/espflash):

```bash
espflash write-bin 0x0 airplay-proxy.bin
```

### Build from source

Install the Rust toolchain for Espressif chips with [espup](https://github.com/esp-rs/espup), plus `ldproxy` and `espflash`. Then:

```bash
source ~/export-esp.sh
make -C proxy flash
```

The first build downloads ESP-IDF v5.4.1 into `proxy/.embuild`; later builds take seconds.

## Getting started

1. Connect the network cable and power the board.
2. Open `http://airplay-proxy.local` and choose your speaker under **Plays on**.
3. On your projector or TV, pair the Bluetooth speaker **AirPlay Proxy**. Play something.

## How it works

```
source ──Bluetooth──▶ buffer ──▶ equalizer + loudness ──▶ AirPlay ──Ethernet──▶ network ──▶ speaker
```

The board receives the Bluetooth audio, holds a fifth of a second of it to smooth out the bursts in which Bluetooth delivers, shapes the sound, and streams it over AirPlay with timestamps that tell the speaker when to play each packet. Since the path takes about 0.8 s in all, the proxy reports that delay to the source, which holds the picture back by the same amount.

The source and the board run on different clocks, so the buffer slowly fills or empties; the proxy corrects for it one sample at a time, inaudibly.

Everything is written in Rust on ESP-IDF, and the AirPlay sender, the mDNS discovery, the web server and the audio processing are small crates of their own with tests that run on a computer.

More detail, with the measurements behind each design choice, is in the [engineering notes](docs/notes.md). The [history](HISTORY.md) tells how the project got here in three days.

## Project layout

| | |
|---|---|
| `proxy/` | the firmware: Bluetooth, Ethernet, settings, web page |
| `crates/raop` | AirPlay sender |
| `crates/delay-line` | audio buffer that follows the clock of the source |
| `crates/tone` | equalizer and loudness |
| `crates/mdns` | discovery of speakers, and the `.local` name of the proxy |
| `crates/httpd` | web server |

Run the tests of a crate with `cargo test` in its directory.

## License

[MIT](LICENSE)
