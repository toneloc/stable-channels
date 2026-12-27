## Stable Channels

[![macOS](https://github.com/toneloc/stable-channels/actions/workflows/mac-build.yml/badge.svg)](https://github.com/toneloc/stable-channels/actions/workflows/mac-build.yml)
[![Windows](https://github.com/toneloc/stable-channels/actions/workflows/windows-build.yml/badge.svg)](https://github.com/toneloc/stable-channels/actions/workflows/windows-build.yml)
[![Linux](https://github.com/toneloc/stable-channels/actions/workflows/linux-build.yml/badge.svg)](https://github.com/toneloc/stable-channels/actions/workflows/linux-build.yml)
[![Android](https://github.com/toneloc/stable-channels/actions/workflows/android-build.yml/badge.svg)](https://github.com/toneloc/stable-channels/actions/workflows/android-build.yml)
[![License: GPLv3](https://img.shields.io/badge/License-GPLv3-blue.svg)](./COPYING)

The Stable Channels Wallet lets users maintain a portion of their bitcoin as a synthetic dollar balance, all while staying self-custodial and 100% in bitcoin. 

<p align="center">
  <img width="280" src="https://github.com/user-attachments/assets/cb6c5508-0602-4348-9242-50e7b9f3d9c4" />
  &#x2003; <!-- em-space (~wide gap) -->
  <img width="280" src="https://github.com/user-attachments/assets/6daf2249-4f76-423d-9632-fe135a0fbe6a" />
</p>

### Downloads
- iOS — in App Store review; link coming soon. The App Store build configuration currently does not include the stability feature.
- [Android (Google Play)](https://play.google.com/store/apps/details?id=com.stablechannels.app) — recommended on Android
- [Android APK](https://github.com/toneloc/stable-channels/releases/latest/download/stable-channels-android.apk) — debug build without push notifications; see the note below
- Mac, Windows and Linux: the [latest release](https://github.com/toneloc/stable-channels/releases/latest). From version 0.12 on, the files are:
  - macOS 11 or newer: `Stable-Channels-mac.dmg`. Open it and drag the app to Applications.
  - Windows 10 or 11: `Stable-Channels-setup.exe`. It needs no administrator.
  - Linux: `Stable-Channels-linux-x86_64.deb` or `Stable-Channels-linux-arm64.deb` for Ubuntu 22.04, Debian 12 and newer, and a `.tar.gz` for other distributions that have `libxdo.so.3` (Arch and Alpine have only a newer one)

The GitHub links point to the latest GitHub release, which can lag behind the store versions. All releases: [Releases](https://github.com/toneloc/stable-channels/releases)

*Note on the APK: it is a debug-signed build with no Firebase push notifications. Push is what triggers stability payments while the app is in the background or closed, so with the APK your balance is only stabilized while the app is open. Use the Google Play version for background stabilization.*

### Overview

Stable Channels ships as an Android app and a desktop app (macOS, Windows, Linux). An iOS app is in App Store review. Every app runs a full Lightning node on the device.

Users fund the wallet by paying a Lightning invoice during onboarding, which opens a channel with the LSP. A new channel starts with no stable balance. The user then chooses how much of their bitcoin to stabilize by making a trade in the app, and can change that amount later with another trade. Each trade pays a 1% fee to the LSP, and up to 99% of the balance can be stabilized; a small bitcoin reserve stays in the channel.

The LSP/Server keeps the user stable by overcollateralizing the Stable Channel by 100% at the time of channel creation. Each user (the stability receiver and the LSP/stability provider) puts in the same amount of bitcoin. 

The stability mechanism works like this: each node refreshes a multi-exchange BTC/USD price consensus every 15 seconds. Six direct USD markets are preferred; a geographically diverse BTC/USDT fallback is used only when at least three independent USDT/USD sources confirm that USDT remains within 0.5% of its dollar peg. At least three agreeing prices are required, outliers are excluded, and stale or suspicious prices can remain visible but cannot move money.

Every 60 seconds, each node compares the dollar value of the stabilized bitcoin with the target, using an accepted price. If the difference is at least 0.1% of the target and at least $0.25, the nodes adjust the channel balance with their counterparty to bring the stability receiver's balance back to its fixed dollar value (e.g., $100,000 of bitcoin). Stability payments on a channel are at least 120 seconds apart. When a mobile app is in the background, the LSP triggers the payment with a push notification.

<p align="center">
  <img src="./photos/sc.gif" alt="Stable Channels Architecture" width="700"/>
</p>

Both parties remain self-custodial and can opt out anytime via cooperative or forced on-chain channel closure. 

The project is in-progress and is built on LDK Node and Rust. Prior versions were compatible with LND and CLN. These legacy implementations can be found here: https://github.com/toneloc/stable-channels-legacy.

Links with examples:
- **Basic example:** [Twitter thread](https://x.com/tonklaus/status/1729567459579945017)
- **In-depth discussion:** [Delving Bitcoin](https://delvingbitcoin.org/t/stable-channels-peer-to-peer-dollar-balances-on-lightning)
- **Podcast discussion:** [Stephan Livera Podcast — Episode 591](https://stephanlivera.com/episode/591/)
- **Settlement details:** [stability_logic.md](./stability_logic.md)
- **Project website:** [StableChannels.com](https://www.stablechannels.com)

### The desktop app

One app for macOS, Windows and Linux with two sides:

- **Wallet**: hold bitcoin, keep part of it at a fixed dollar value, send and receive.
- **Server**: the dashboard for people who run a Stable Channels LSP. It connects to the LSP's own services, which run elsewhere. Whoever only uses the wallet never sees this side.

Closing the window keeps the wallet running, so the dollar value stays steady. Quit ends it.

#### Run from source

```bash
cargo run --release --locked -p lsp-server-gui
```

This starts the app on mainnet, with real bitcoin.

- Linux needs the web view and its tools first: `sudo apt install libwebkit2gtk-4.1-dev libgtk-3-dev libxdo-dev pkg-config`. To use the tray and the keychain it also needs `libayatana-appindicator3-1` and a keyring such as GNOME Keyring or KWallet.
- Windows needs Perl for OpenSSL: `winget install StrawberryPerl.StrawberryPerl`.

Always build with `--locked` so cargo uses the exact dependency versions pinned in the committed `Cargo.lock` instead of re-resolving them. Treat any `Cargo.lock` change as a reviewed change — never update dependencies to versions published the same day (see the 2026-08-20 arrayref supply-chain attack, RUSTSEC-2026-0260).

A debug build (without `--release`) can keep everything in a folder of its own, away from your wallet and your system's keychain:

```bash
STABLE_CHANNELS_HOME=~/stable-channels-trial cargo run --locked -p lsp-server-gui
```

#### Build the packages

Each script runs on its own system and writes to `dist/`:

| System | Script |
|---|---|
| macOS | `server/lsp-server-gui/macos/package.sh` |
| Windows, with Inno Setup 6 | `server\lsp-server-gui\windows\package.ps1` |
| Linux | `server/lsp-server-gui/linux/package.sh` |

Their first lines name what they need to sign the result. Without that the package works, but macOS and Windows warn about it.

#### Where the wallet is

- Linux: `~/.local/share/StableChannels/wallet`
- macOS: `~/Library/Application Support/StableChannels/wallet`
- Windows: `%LOCALAPPDATA%\StableChannels\wallet`

The recovery phrase in it is encrypted with a key that only your system's keychain has, so a copy of this folder is not a backup. Write the words down with **Settings → Backup**.

#### From the old desktop wallet

Versions before 0.12 kept their wallet in `StableChannels/user`. The app says so when it finds one, leaves that folder alone and does not open it. To take the money along:

1. Open the wallet in [the old version](https://github.com/toneloc/stable-channels/releases/tag/v0.9.9) and close its channel in the settings.
2. Wait until the closed channel's bitcoin is on-chain.
3. Restore the same recovery phrase in this app, or send the bitcoin to an address of its new wallet.

Restoring the phrase while the channel is still open can only force-close it.

#### A forgotten app password

The recovery phrase of the wallet removes it. Without a wallet, the token this app signs in with or an admin token of your LSP does. If those are lost too, delete the entry `app-lock` of `com.stablechannels.wallet` in your system's keychain. The password guards the screen, not the files on the computer.

#### Another network or LSP

A wallet without an open account can move to another LSP in its settings. The defaults, the network among them, are constants in `src/constants.rs`. A build for a test network keeps its wallet in a folder of its own, such as `wallet-signet`.

### Everything else

The LSP backend lives in its own workspace and is under active development:
- [server/README.md](./server/README.md) — architecture, auth model, and how to run the LSP daemon and connect the app to it
- [umbrel/README.md](./umbrel/README.md) — running the LSP as an Umbrel app

The mobile apps have their own guides: [android/README.md](./android/README.md) and [ios/StableChannels/README.md](./ios/StableChannels/README.md).

### Contributing

After cloning, install the git hooks (one-time):

```bash
./.githooks/install.sh
```

This points git at `.githooks/` so the pre-commit checks (secret scanning, `cargo fmt`, `cargo clippy`, `swiftformat`, `ktfmt`, large-file guard) run automatically on every commit.

### Stable Channels Process

When the accepted price of bitcoin changes by more than the threshold:

- **(a) Goes up:**
  - **User/Stable Receiver loses bitcoin.**
    - Less bitcoin is needed to maintain the dollar value.
    - The User/Stable Receiver pays the LSP/Stable Provider.
  
- **(b) Goes down:**
  - **User/Stable Receiver gains bitcoin.**
    - More bitcoin is needed to maintain the dollar value.
    - The LSP/Stable Provider pays the User/Stable Receiver.
  
- **(c) Stays the same, or moves less than the threshold:**
  - **No action required.**

*Note: Stable Channels are currently non-routing channels. The wallet can send and receive Lightning and on-chain payments, but it does not forward payments for other nodes.*

## Payout Examples (entry = $100,000/BTC)

Each side puts in 1 BTC at $100,000. The figures below exclude the 1% trade fee.

Abbreviations:
- SR = Stable Receiver (targeting $100,000)
- SP = Stable Provider
- Δ = Delta / Change

| Price Change (%) | New BTC Price | SR (BTC) | SR (USD) | SP (BTC) | SP (USD) | SR Fiat Δ$ | SR BTC Δ | SR Fiat Δ% | SR BTC Δ% | SP Fiat Δ$ | SP BTC Δ | SP Fiat Δ% | SP BTC Δ% |
|------------------|---------------|----------|----------|----------|----------|------------|----------|------------|-----------|------------|----------|------------|-----------|
| -30              | 70,000.00     | 1.43     | 100,000.00| 0.57    | 40,000.00| 0.00       | +0.43    | 0%         | +42.86%   | -60,000.00 | -0.43    | -60.00%    | -42.86%   |
| -20              | 80,000.00     | 1.25     | 100,000.00| 0.75    | 60,000.00| 0.00       | +0.25    | 0%         | +25.00%   | -40,000.00 | -0.25    | -40.00%    | -25.00%   |
| -10              | 90,000.00     | 1.11     | 100,000.00| 0.89    | 80,000.00| 0.00       | +0.11    | 0%         | +11.11%   | -20,000.00 | -0.11    | -20.00%    | -11.11%   |
| 0                | 100,000.00    | 1.00     | 100,000.00| 1.00    | 100,000.00| 0.00      | 0.00     | 0%         | 0%        | 0.00       | 0.00     | 0%         | 0%        |
| 10               | 110,000.00    | 0.91     | 100,000.00| 1.09    | 120,000.00| 0.00      | -0.09    | 0%         | -9.09%    | +20,000.00 | +0.09    | +20.00%    | +9.09%    |
| 20               | 120,000.00    | 0.83     | 100,000.00| 1.17    | 140,000.00| 0.00      | -0.17    | 0%         | -16.67%   | +40,000.00 | +0.17    | +40.00%    | +16.67%   |
| 30               | 130,000.00    | 0.77     | 100,000.00| 1.23    | 160,000.00| 0.00      | -0.23    | 0%         | -23.08%   | +60,000.00 | +0.23    | +60.00%    | +23.08%   |

### Acknowledgements

Thanks to countless open-source bitcoin developers and organizations who have made this work possible. Satoshi Lives!

Thanks to all of the Lightning Network core developers, and all of the bitcoin open-source devs on whose giant shoulders we stand. 
