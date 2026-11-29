# Rust Player

Rust Player is a lightweight desktop music player built in Rust with Slint. It scans your music folder, organizes tracks into playlists and favorites, and supports shuffle and repeat. You can also search YouTube and download audio with `yt-dlp` and FFmpeg.

## Build and run

Install the stable Rust toolchain with [rustup](https://rustup.rs/).

- **Windows** — Use the MSVC Rust toolchain and install the Desktop development with C++ workload from the Visual Studio Build Tools.
- **Ubuntu and Debian** — Install the build tools and ALSA development headers with `sudo apt install build-essential pkg-config libasound2-dev`.

From the repository root, run:

```sh
cargo run --locked --release -p player-app
```

The executable is `target/release/rustplayer.exe` on Windows and `target/release/rustplayer` on Linux. On first launch, Rust Player scans your music folder in the background. It saves downloads in its `RustPlayer` subfolder and adds them to the library automatically. On Windows, the library database is stored at `%APPDATA%\RustPlayer\data\library.db`.

### Optional YouTube features

Install [yt-dlp](https://github.com/yt-dlp/yt-dlp/releases) for search. For audio downloads, also install [FFmpeg and FFprobe](https://ffmpeg.org/download.html). Put the executables on your `PATH` or in a `tools` folder beside the Rust Player executable. For a local release build that folder is `target/release/tools/`.

Use the download feature for content you have permission to download. If YouTube changes break integration, update `yt-dlp` using the app's **Update yt-dlp** button or the package manager you installed it with.

## Playback and library

- Supported formats include MP3, M4A/AAC, FLAC, Ogg Vorbis, and WAV.
- Playlists and favorites are saved in the library database. Volume, shuffle, repeat, and the play queue are session settings.

## Development

| Crate | Purpose |
| --- | --- |
| `player-core` | Domain types, queue, and download job states |
| `player-audio` | Playback engine |
| `player-library` | SQLite library, metadata, scanning, playlists, and favorites |
| `player-downloader` | `yt-dlp` and FFmpeg integration |
| `player-app` | Slint interface and application wiring |

Run `cargo test --workspace --locked` to test the workspace. See [CONTRIBUTING.md](CONTRIBUTING.md) for pull requests and bug reports.

## License

Rust Player is licensed under the [GNU General Public License, version 3 only](LICENSE) (`GPL-3.0-only`). Slint is used under its [GPLv3 license option](https://slint.dev/get-started#choose-a-license).
