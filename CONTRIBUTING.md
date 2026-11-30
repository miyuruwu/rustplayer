# Contributing to Rust Player

See the [build instructions](README.md#build-and-run) for platform prerequisites. Before submitting a pull request, run the workspace tests from the repository root:

```sh
cargo test --workspace --locked
```

The downloader integration tests run on Unix and use a fake `yt-dlp` executable. You can run the test suite without installing `yt-dlp` or FFmpeg.

For bug reports, include your operating system, the Rust Player version or commit, and the steps to reproduce the issue. For YouTube-related bugs, also include the `yt-dlp` version. Remove personal file paths and account details from logs before posting them.

In a pull request, describe the behavior you changed and how you tested it. Contributions are licensed under the project's [GPL-3.0-only license](LICENSE).

## Development logs

Run `cargo run --locked -p player-app` to see debug logs in the terminal. Rust Player also writes `rustplayer.log` beside its library database (`%APPDATA%\RustPlayer\data\rustplayer.log` on Windows). The log records the build profile, process ID, background job timings, and actions such as sorting, playback queue changes, imports, and downloads.

Release builds default to `info`. Set `RUSTPLAYER_LOG` before launch to change the level. In PowerShell, run the following to capture a release run with development detail.

```powershell
$env:RUSTPLAYER_LOG = "debug"
cargo run --locked --release -p player-app
```

## Windows releases

Run `./scripts/package-windows.ps1` from PowerShell on a 64-bit Windows development machine to build `target/dist/RustPlayer-Windows-x64.zip`. A version tag such as `v0.1.0` pushed to GitHub runs the Windows tests and publishes that ZIP as a release asset alongside the source archives for the tag.
