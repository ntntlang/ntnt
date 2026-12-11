# Unreleased

## Video and audio from `serve_static`

Safari and iOS play a video only when the server sends it in byte ranges. `serve_static` now answers a single `Range` request for a video or audio file with `206 Partial Content`, so self-hosted video plays there, where it used to show only a still frame. Video, audio and WebVTT caption files also carry their media types instead of `application/octet-stream`, and video and audio are no longer gzip-compressed. Apps do not need to change.

See [NTNT v0.6.7](v0.6.7.md) for the latest release announcement and upgrade guidance.
