# PeerTubeVR node and CLI

The Rust node captures, publishes, discovers, forwards and plays live public feeds. The same crate builds the Android native library used by the Quest viewer. Version 0.1.0 supports one active publisher and one active player per profile. All balances are test bytes at an individual publisher.

## Build and start

Use a current stable Rust toolchain with edition 2024, a C compiler and a linker. SQLite is built from bundled sources. Broadcasting and media tests use an external FFmpeg with H.264, AAC, HLS, fMP4 and lavfi support. The relay does not launch a media decoder.

~~~sh
cargo build --release --locked --bins
export PATH="$PWD/target/release:$PATH"
ptvr doctor
ptvr node run --init --test-credit 1GB
~~~

Keep the last command running. It creates an identity if missing, binds a random loopback QUIC port and prints an address ending in `/p2p/PEER_ID`. A profile is locked while running. `ptvr doctor` shows the default profile path. Select a different one with `--home DIR` or `PTVR_HOME`. Use `--json` for compact JSON responses. Run `ptvr --help` and subcommand help for the exact syntax.

In another terminal using the same profile, start a public source. Set PATH in every new shell or use the full executable path.

~~~sh
ptvr status
ptvr wallet nickname FerryCam
ptvr stream start --test-pattern --title "Harbour" --description "Test crossing" \
  --tag toronto --projection 180 --layout sbs-lr --width 1920 --mbps 6 --confirm-live
~~~

Start a second node with its own profile. Substitute the full publisher address printed by the first node.

~~~sh
ptvr --home ./viewer node run --init --peer "$PUBLISHER_ADDRESS"
~~~

In a fourth shell or tab, search for the feed and copy its `id`. Give it at least three segments before opening the player.

~~~sh
ptvr --home ./viewer search FerryCam --tag toronto --projection 180
ptvr --home ./viewer watch "$STREAM_ID" --max-spend 500MB --yes
ptvr --home ./viewer close
ptvr --home ./viewer node stop
ptvr stream stop
ptvr node stop
~~~

The browser player uses a regular video element for flat feeds and WebGL 2 for panoramic feeds. It uses native HLS when available or bundled hls.js light 1.6.13. Choose `--player vlc`, `--player ffplay` or `--player url` for other playback. URL mode returns a temporary loopback playlist and player URL. Protect both as bearer credentials. The desktop panoramic view uses the left eye of stereo content. VLC and FFplay open the encoded layout directly.

## Inspect a public manifest

Use `ptvr --json stream manifest "$STREAM_ID" > announcement.json` on a connected receiver. This exports the public stream ID, publisher ID, protobuf-encoded Ed25519 public key, exact signed message and signature. The last three fields are hexadecimal. Metadata inside the message is public. The export contains no private key, session URL or media decryption key. The [ledger replay test](https://github.com/LoFenk/ptvr-ledger) independently verifies the signature and stream ID before using the encoded sizes and ciphertext hashes of a complete fragment pair.

## Leave a computer relaying

~~~sh
peertubevr-node --init --lan --listen /ip4/0.0.0.0/udp/0/quic-v1 \
  --upload-limit 50Mbps --monthly-limit 500GB
~~~

The equivalent foreground command is `ptvr node run --init --relay` with the same flags. No service is installed. On a trusted LAN use the same listen and discovery flags on the publisher and viewer. Omit `--lan` for manual introductions. For TCP, use an address such as `/ip4/0.0.0.0/tcp/4001`. Listening on all interfaces can expose a node beyond the LAN. There is no private mode for broadcasts.

~~~sh
ptvr peers list
ptvr peers add "$PUBLISHER_ADDRESS"
ptvr relay stats
ptvr relay pause
ptvr relay limits --upload 25Mbps --monthly 150GB
ptvr relay resume
ptvr wallet balance --publisher "$PUBLISHER_ID"
ptvr wallet allocate --publisher "$PUBLISHER_ID" --to "$HEADSET_ID" --total 50MB --yes
~~~

Pass a full multiaddress to `peers add`. Use bare peer IDs for wallets. Balance queries and allocations need a direct connection to the publisher. The destination may be offline if its ID is already known. Check the entire ID yourself. The total is cumulative per sender, publisher and recipient. Raising 50 MB to 75 MB sends 25 MB. Repeating the same total sends zero. Lower totals fail. Only a wallet with earnings and enough remaining balance can allocate. A fresh trial grant alone cannot be allocated.

Byte units are decimal. Limits apply to requested and sent media payloads including initialization and encryption overhead. A failed or retried request can still consume the allowance. Control traffic and transport overhead are excluded. SQLite keeps usage by UTC calendar month. Runtime limit changes and the relay toggle reset on restart. Set the startup flags for lasting defaults. A nominal 12 Mbps feed requires upload headroom for burstier segments and each simultaneous recipient.

## Camera and file input

To try the built-in cameras on a trusted LAN, run this on each laptop. The test grant lets new viewers start watching. This listens on all IPv4 interfaces.

~~~sh
ptvr node run --init --lan --listen /ip4/0.0.0.0/udp/0/quic-v1 --test-credit 1GB
~~~

In a second terminal run `ptvr devices`. Use a camera from `video_inputs`. For example, this command publishes a silent laptop webcam on Linux. Replace the input and title on each machine. The camera is public to connected peers.

~~~sh
ptvr stream start --camera /dev/video0 --title "Desk" --projection flat --width 1280 --mbps 3 --confirm-live
ptvr search --projection flat
ptvr watch "$OTHER_LAPTOP_STREAM_ID" --max-spend 500MB --yes
ptvr stream stop
~~~

The flat projection uses the wire value `0` with `mono` layout. It preserves the source display aspect ratio and pads to a 16:9 frame. It also works with `--test-pattern` and `--file`. For 180° or 360° use a pre-stitched equirectangular source. Older nodes reject flat listings.

Choose a source from the following examples. Microphones are optional.

| Input | Example |
| --- | --- |
| macOS AVFoundation | `--camera 0 --mic 0` |
| Windows DirectShow | `--camera "Camera name" --mic "Microphone name"` |
| Linux V4L2 and ALSA | `--camera /dev/video0 --mic default` |
| Loop a local MP4 or MOV in real time | `--file /absolute/path/stitched.mp4` |

Omit `--mic` for a camera without microphone capture. The test pattern includes a synthetic tone. Files use their first audio stream if available. Capture defaults to 1920 pixels wide and a 12 Mbps target. Widths are 960, 1280, 1920, 2560 and 3840. Mono 180° uses a square image up to 1920 wide. Mono 360° and stereo 180° use 2:1 frames. Stereo is left eye then right eye. Choose `--encoder software`, `videotoolbox`, `nvenc` or `qsv` to override automatic selection. Auto uses VideoToolbox for Mac camera and file sources and libx264 otherwise. Check `ptvr status` for asynchronous capture errors.

## Protocol and trust

- `src/mesh.rs` uses libp2p QUIC or TCP with Noise and Yamux, optional mDNS and bounded request/response CBOR. Nodes poll connected peers. A relay may announce a directly connected publisher. There is one forwarding hop, no project server or global search index.
- `src/capture.rs` launches FFmpeg with fixed arguments, targeting H.264 at 30 fps and two-second fMP4 fragments. `src/wire.rs` signs the rolling manifest with Ed25519 and uses XChaCha20-Poly1305 for media. The initialization fragment is clear. A peer checks the advertised digest and length. The signed data uses a versioned, domain-separated JSON encoding inside the CBOR transport.
- `src/lib.rs` checks the ciphertext before signing a receipt. The publisher validates the live fragment and seller, transfers bytes in one SQLite transaction and returns a signed key grant sealed to the viewer's ephemeral key. A repeated buyer, stream and sequence cannot generate a second payout. A conflicting seller or amount is rejected. The publisher still has to be online to grant keys. A signed receipt does not prove two identities are independent.
- `src/store.rs` persists payouts, balances, allocations, usage and nickname in `node.sqlite`. Live search is an in-memory SQLite FTS5 index with exact tag filtering. The cache is limited to 48 entries or 64 MiB. This excludes in-flight buffers, socket queues and decoder memory.
- `src/control.rs` binds the admin endpoint to loopback and checks an ephemeral bearer token. Browser-origin admin requests are denied. Playback uses a separate random session URL, one active session per profile, a spend cap and a 60-second inactivity timeout. A failed in-flight purchase can reserve session budget until the session ends.
- Keep `identity.key`, `api.json`, profiles and player URLs private. The identity is stored unencrypted, with Unix file-mode checks. An OS key vault, sandboxed media workers, secret recovery, abuse resistance, a production ledger and broad interoperability tests remain open. Use disposable profiles and trusted test peers.

## Tests

~~~sh
cargo test --release --locked
python3 -B tests/swarm.py
python3 -B tests/benchmark.py
~~~

The Python tests need built release binaries, FFmpeg and loopback sockets. On a Mac, prefix the benchmark with `PTVR_ENCODER=videotoolbox` to use the hardware encoder. The browser test uses Node.js, playwright-core 1.55.0 and a local Chromium-family executable specified by `CHROME_PATH`. Run `node tests/player.cjs`. It creates disposable profiles and checks all four formats.

- `python3 -B tests/webcam.py` on macOS or Linux uses a simulated 4:3 camera with the real encoder, two loopback profiles and FFprobe. It verifies that the decoded picture has the expected side bars and the feed has no audio track.
- `python3 -B tests/lan.py /path/to/linux-x64/ptvr` uses two disposable Docker containers on a dedicated bridge. Have an amd64 `debian:bookworm-slim` image cached. The test uses host FFmpeg to create media and substitutes those fragments for actual cameras. Both peers must discover one another via multicast, search for a flat listing, receive the other feed intact and retire both listings. No hardware is exposed to the containers.
