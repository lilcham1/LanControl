# LanControl

**Give every app its own internet connection.** LanControl is a free Windows app that uses your Ethernet, Wi‑Fi and phone tether at the same time: play on one while you download on another.

![LanControl with a rule for Dota 2 on the phone and one for Steam on Ethernet](docs/lancontrol.png)

- **Rules per game or app.** Running games and apps are in a list: click one's connection to switch it, also during a match. The rule covers the whole game folder.
- **Your default connection.** One click makes another connection the default for everything else, without unplugging anything.
- **Combine connections.** Let one program spread its connections over several.
- **Anti-cheat mode.** Routes without a network driver, for games that may not accept one.
- **Phone data counter.** See what you used this month and which apps used it, and get a warning before you reach your limit.
- **Steps aside if it fails.** If its packet handling stops, traffic goes back to normal.
- **No account, no server, no tracking.** Everything stays on your PC.

## Install

1. Download `LanControl-…-win-x64.zip` from the [latest release](https://github.com/lilcham1/LanControl/releases/latest).
2. Unzip it to a folder in `C:\Program Files`, for example `C:\Program Files\LanControl`.
3. Run `lancontrol.exe`. Windows asks for administrator rights, which changing routes needs.

The app is not code-signed, so Windows SmartScreen can warn you about an unknown publisher. It is built for 64-bit Windows and tested on Windows 11.

The [user guide](docs/USER-GUIDE.md) explains everything in the window.

## Good to know

- One download cannot be faster than the connection it is on. Combining helps programs that open many connections.
- **Anti-cheat:** normally LanControl uses the [WinDivert](https://reqrypt.org/windivert.html) network driver. Some strict anti-cheats may not accept it. Use Anti-cheat mode and restart the PC before you play such a game. Nobody can promise that every anti-cheat accepts it.
- LanControl looks for a newer version once a day, on GitHub. You can turn that off.
- A rule applies right away, also to programs that already run. A match in progress moves too. Most games go on, as when you pull a cable, but one that does not accept a new address may reconnect.

## Build

You need Rust and the Visual Studio C++ build tools.

```powershell
cargo test --lib
powershell -ExecutionPolicy Bypass -File scripts\package.ps1
```

`cargo run --bin ui_preview -- --demo` shows the window with made-up data, without administrator rights or a driver.

## Licences

LanControl comes with the unmodified WinDivert 2.2.2 library and driver, used under the GNU LGPL version 3; see [its licence](vendor/WinDivert/LICENSE) and [its source code](https://github.com/basil00/WinDivert/tree/v2.2.2). The `windivert` Rust library is under the LGPL too, so you may change and rebuild LanControl with your own version of it. The licences of all Rust libraries are in `THIRD-PARTY-LICENSES.txt` of each download.

LanControl is not affiliated with the makers of the games and apps it lists.
