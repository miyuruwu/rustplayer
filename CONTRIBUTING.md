# Contributing to Rust Player

See the [build instructions](README.md#build-and-run) for platform prerequisites. Before submitting a pull request, run the workspace tests from the repository root:

```sh
cargo test --workspace --locked
```

The downloader integration tests run on Unix and use a fake `yt-dlp` executable. You can run the test suite without installing `yt-dlp` or FFmpeg.

For bug reports, include your operating system, the Rust Player version or commit, and the steps to reproduce the issue. For YouTube-related bugs, also include the `yt-dlp` version. Remove personal file paths and account details from logs before posting them.

In a pull request, describe the behavior you changed and how you tested it. Contributions are licensed under the project's [GPL-3.0-only license](LICENSE).
