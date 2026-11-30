# Rust Player

Rust Player is a lightweight desktop music player built in Rust with Slint. It scans your music folder, organizes tracks into playlists and favorites, and supports shuffle and repeat. You can also search YouTube and download audio with `yt-dlp` and FFmpeg.

[Release notes](CHANGELOG.md)

## Get Rust Player for Windows

1. Open [Releases](../../releases/latest) and download **RustPlayer-Windows-x64.zip** under **Assets**.
2. In File Explorer, right-click the ZIP and choose **Extract All**.
3. Install [yt-dlp.exe](https://github.com/yt-dlp/yt-dlp/releases) for search. Install [FFmpeg and FFprobe](https://www.gyan.dev/ffmpeg/builds/) for audio downloads, download **ffmpeg-git-essentials.7z**, extract the file, open **bin** and copy **ffmpeg.exe** and **ffprobe.exe**
4. Create a folder named **tools** and put the mentioned files in it, remember to put the **tools** folder in the same folder as **rustplayer.exe**
3. Open the extracted folder and double-click **rustplayer.exe**.

Rust Player checks your Music folder automatically. If your songs are elsewhere, click **Add music folder…** in the Library and choose the folder that contains them. Click a song to play it. Right-click a song to like it or add it to a playlist. When you add more files to one of those folders, click **Refresh library**. The app remembers the folders you add and leaves your music files where they are.

### Import Spotify and YouTube Music playlists

Click **Import playlists…** in the sidebar.

- **Spotify** — Request your [Spotify account data](https://www.spotify.com/account/privacy/). Extract the downloaded ZIP and choose a `Playlist*.json` file. You can also import a CSV with track and artist columns, such as `Track Name` and `Artist Name(s)`.
- **YouTube Music** — Paste a public or unlisted playlist link. This uses the optional `yt-dlp` tool below. For private playlists, extract your [Google Takeout](https://takeout.google.com/) export of YouTube and YouTube Music and choose the playlist's video CSV.

Rust Player matches imported songs by YouTube video ID or song title and artist. Downloaded and **Online only** songs play in playlist order. YouTube songs imported for streaming also appear in your Library. Songs without a matching file or YouTube video ID appear as **Unavailable** in the same list. Right-click one and choose **Choose audio file…** to link a local copy, or use **Remove from playlist** to drop the entry.

## Build and run

Install the stable Rust toolchain with [rustup](https://rustup.rs/).

- **Windows** — Use the MSVC Rust toolchain and install the Desktop development with C++ workload from the Visual Studio Build Tools.
- **Ubuntu and Debian** — Install the build tools and desktop development headers with `sudo apt install build-essential pkg-config libasound2-dev libfontconfig-dev libwayland-dev`. The music folder picker uses XDG Desktop Portal or Zenity.

Run this command from the repository root.

```sh
cargo run --locked --release -p player-app
```

The executable is `target/release/rustplayer.exe` on Windows and `target/release/rustplayer` on Linux. Rust Player saves downloads in the `RustPlayer` subfolder of your Music folder and adds them to the library automatically. On Windows, the library database is stored at `%APPDATA%\RustPlayer\data\library.db`.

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

Rust Player's manual review for unmatched songs follows the same principle as the [playlist transfer workflow in ytm-rs](https://github.com/grapedjuice/ytm-rs/blob/b76ce7c777dc976ec6f32289866c603fd5af6b3c/src/transfer/mod.rs).

## License

Rust Player is licensed under the [GNU General Public License, version 3 only](LICENSE) (`GPL-3.0-only`). Slint is used under its [GPLv3 license option](https://slint.dev/get-started#choose-a-license).
