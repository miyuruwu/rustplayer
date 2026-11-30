# Release notes

## v0.3.0

- Right-click a YouTube search result and choose **Add to library** to save it for streaming. The **Online only** label identifies songs without a local copy.
- Play imported playlists in one queue that includes local and streaming songs. Rust Player prefers the local copy when available and skips unavailable entries during playback.
- Click a song to play it and right-click it for actions such as liking, downloading, and managing playlists. **Delete download** opens an in-app confirmation and keeps the song available online in the Library and playlists after its local file is deleted.
- Use **Sort by** in the Library, Liked Songs, and playlists to sort by name or date added. Choose **Playlist order** to restore the original sequence.
- Online playback can resume from the last position after a stream cuts off. Development logs capture queue changes, scans, imports, and download timings in the terminal and log file.

Extract `RustPlayer-Windows-x64.zip` and open `rustplayer.exe`. The included `START-HERE.txt` covers library setup and the optional YouTube tools.
