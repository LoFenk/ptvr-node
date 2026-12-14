# Pepper Tube VR node and CLI

The Rust node captures, publishes, discovers, forwards and plays live public feeds. The same crate builds the Android native library used by the Quest viewer. Version 0.1.0 supports one active publisher and one active player per profile. The viewer tracks one starter allowance and each publisher settles its own test credits.

## Build and start

Use a current stable Rust toolchain with edition 2024, a C compiler and a linker. SQLite is built from bundled sources. Broadcasting and media tests use an external FFmpeg with H.264, AAC, HLS, fMP4 and lavfi support. The relay does not launch a media decoder.

~~~sh
cargo build --release --locked --bins
export PATH="$PWD/target/release:$PATH"
ptvr doctor
ptvr node run --init
~~~

Keep the last command running. It creates an identity if missing, binds a random loopback QUIC port and prints an address ending in `/p2p/PEER_ID`. A profile is locked while running. `ptvr doctor` shows the default profile path. Select a different one with `--home DIR` or `PTVR_HOME`. Use `--json` for compact JSON responses. Run `ptvr --help` and subcommand help for the exact syntax.

New installations use the PepperTubeVR profile directory. Upgrades reuse the existing profile in place so the wallet, credit balance, saved devices and running node stay together. If both profiles are initialized, the new one takes precedence. Use `ptvr doctor` to check the active path. An explicit `--home` or `PTVR_HOME` still takes priority.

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
# When finished watching
ptvr --home ./viewer close
ptvr --home ./viewer node stop
ptvr stream stop
ptvr node stop
~~~

Keep [Pepper Tube VR desktop](https://github.com/LoFenk/ptvr-desktop) open on the viewer profile while using `watch`. For this example, start it with `PTVR_HOME="$PWD/viewer" ptvr-desktop` from the same directory. Video opens in its Watch tab. Desktop playback requires FFmpeg and starts muted. Select **Stop watching** or run `ptvr --home ./viewer close` to end the session.

The CLI and desktop use the same authorized session. Treat the loopback playlist in machine-readable output as a bearer credential. Avoid sharing it in logs or screenshots.

## Test a connection

Run `ptvr peers speed-test` after a second updated device connects. No stream or external service is needed. The test prefers a local connection. Use `--lan-only` to require one or `--peer PEER_ID` to select a specific connected device. Discovery advertises support in the directory response.

The test measures response time, uploads 250 KB of random bytes and checks that the same bytes come back. Rates include transport and request overhead. They estimate a short transfer between these two apps. The node accepts only one pending return sample and ties it to the authenticated device, route type, random token and an eight-second expiry. Tests are rate limited. Each internet test uses 500 KB of each device’s monthly payload allowance. LAN tests stay outside that allowance. Neither type changes video credit, starts playback or generates relay earnings.

Run `python3 -B tests/speed.py` after building the CLI to check both modes with temporary profiles.

## Inspect a public manifest

Use `ptvr node stop --if-idle` for automated cleanup. The node stays online while it is broadcasting, watching or relaying.

Use `ptvr stream stop --capture "$CAPTURE_ID"` to stop a specific capture safely. Get its ID from `ptvr status` or the stream start response. If another broadcast has since taken its place, the command returns `stopped: false`.

Use `ptvr --json stream manifest "$STREAM_ID" > announcement.json` on a connected receiver. This exports the public stream ID, publisher ID, protobuf-encoded Ed25519 public key, exact signed message and signature. The last three fields are hexadecimal. Metadata inside the message is public. The export contains no private key, session URL or media decryption key. The [ledger replay test](https://github.com/LoFenk/ptvr-ledger) independently verifies the signature and stream ID before using the encoded sizes and ciphertext hashes of a complete fragment pair.

## Leave a computer relaying

~~~sh
peppertubevr-node --init --lan --listen /ip4/0.0.0.0/udp/0/quic-v1 \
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

Pass a full multiaddress to `peers add`. Use bare peer IDs for wallets. Balance queries and allocations need a direct connection to the publisher. The destination may be offline if its ID is already known. Check the entire ID yourself. The total is cumulative per sender, publisher and recipient. Raising 50 MB to 75 MB sends 25 MB. Repeating the same total sends zero. Lower totals fail. Only a wallet with earnings and enough remaining balance can allocate. Only unspent earnings can be sent. The starter allowance and incoming allocations cannot be forwarded.

Byte units are decimal. The upload rate applies on every connection. Monthly limits apply to requested and sent internet media payloads including initialization and encryption overhead. A failed or retried request can still consume the allowance. Control traffic and transport overhead are excluded. SQLite keeps usage by UTC calendar month. Runtime limit changes and the relay toggle reset on restart. Set the startup flags for lasting defaults. A nominal 12 Mbps feed requires upload headroom for burstier segments and each simultaneous recipient.

## Discovery, previews and credit

Desktop and Quest enable mDNS on startup. A standalone CLI node defaults to loopback and accepts the network flags above. Use a trusted network. Internet bootstrap needs a reachable peer. Nodes started with `--lan` retry non-loopback addresses saved through `ptvr peers add`. There is no hosted directory or automatic NAT traversal.

- `ptvr status` includes `lan_peers`, `viewing_lan`, `credit_bytes`, lifetime-of-process media totals and separate LAN counters. `uploaded` and `downloaded` are monthly internet usage.
- `ptvr search --thumbnails` queues missing previews. Repeat to read `thumbnail` (base64 JPEG) and `captured` (Unix seconds). The publisher signs a frame from an encoded fragment about once a minute. A relay can forward it. Receivers verify the publisher, digest, stream and freshness. Stills expire at five minutes. Search reports `lan` and `preferred_peer` with or without stills.
- The node classifies an authenticated connection using its transport address and a matching active local interface. Loopback and directly attached private or link-local subnets can qualify. A VPN or unusual network configuration can affect classification. An all-LAN path takes priority. Within a class the node estimates transfer time from recent latency, delivery rate and failures. Once free, a session cannot automatically switch to paid playback. Use `--max-spend 0B --yes` to require a free connection. Desktop and Quest send this limit for a LAN selection, even if the route changes after the list was drawn.
- Local playback bypasses the spend cap, settlement and monthly internet cap. A local relay carrying a remote stream earns nothing on its LAN hop. The remote delivery still costs credit.
- The initial allowance defaults to 1 GB per profile. Use `--test-credit 0B` to simulate a zero allowance. The client records confirmed purchases across publishers. Earnings at one publisher cannot refill the shared starter allowance. Reopening a fragment with its original seller reuses the purchase. A refused grant leaves the session budget intact. `ptvr wallet balance` shows this profile's aggregate credit. With `--publisher`, it queries that publisher's separate ledger. Only earnings at that issuer can offset its debits or be allocated there.
- This is cooperative accounting. New identities, modified clients, untrusted relays and dishonest publishers prevent global enforcement. A LAN-only viewer and both hops of a local relay must run current builds.

## Camera and file input

To try the built-in cameras on a trusted LAN, run this on each laptop. LAN viewing is free. This listens on all IPv4 interfaces.

~~~sh
ptvr node run --init --lan --listen /ip4/0.0.0.0/udp/0/quic-v1
~~~

In a second terminal run `ptvr devices`. Use a camera from `video_inputs`. For example, this command publishes a silent laptop webcam on Linux. Replace the input and title on each machine. The camera is public to connected peers.

~~~sh
ptvr stream start --camera /dev/video0 --title "Desk" --width 1280 --mbps 3 --confirm-live
ptvr search --projection flat
ptvr watch "$OTHER_LAPTOP_STREAM_ID" --max-spend 0B --yes
ptvr stream stop
~~~

Camera input defaults to `--projection auto`. Common built-in webcams use 2D directly. For other devices the CLI checks the selected name and runs a video-only FFprobe for up to three seconds after confirmation. Linux uses the V4L2 device label. The CLI checks the dimensions, spherical mapping and stereo layout before FFmpeg starts encoding. The selected format is included in the signed listing and shown in `ptvr status` while live. The probe never saves video or requests microphone input.

A 2:1 frame alone cannot distinguish mono 360° from stereo 180°. Unrecognized feeds default to 2D. If the driver hides the layout, CLI overrides are `--projection flat`, `--projection 360`, `--projection 180` and `--projection 180 --layout sbs-lr`. Files and test patterns retain their 360° default. Automatically detected mono 180° is capped at 1920 pixels wide.

The flat projection uses the wire value `0` with `mono` layout. It preserves the source display aspect ratio and pads to a 16:9 frame. It also works with `--test-pattern` and `--file`. For 180° or 360° use a pre-stitched equirectangular source. Older nodes reject flat listings.

Choose a source from the following examples. Microphones are optional.

| Input | Example |
| --- | --- |
| macOS AVFoundation | `--camera "FaceTime HD Camera" --mic 0` |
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
- Keep `identity.key`, `api.json`, profiles and session URLs private. The identity is stored unencrypted, with Unix file-mode checks. An OS key vault, sandboxed media workers, secret recovery, abuse resistance, a production ledger and broad interoperability tests remain open. Use disposable profiles and trusted test peers.

## Tests

~~~sh
cargo test --release --locked
python3 -B tests/free_lan.py
python3 -B tests/swarm.py
python3 -B tests/benchmark.py
~~~

The Python tests need built release binaries, FFmpeg and loopback sockets. On a Mac, prefix the benchmark with `PTVR_ENCODER=videotoolbox` to use the hardware encoder. The desktop repository includes playback tests for all four formats.

- `python3 -B tests/webcam.py` on macOS or Linux uses a simulated 4:3 camera with the real encoder, two loopback profiles and FFprobe. It verifies the side bars, the absence of audio and the 2D fallback when a probe fails. Simulated spherical and stereo metadata exercise the three panoramic modes. The test checks the listing, viewer session and encoded dimensions for each mode.
- `python3 -B tests/lan.py /path/to/linux-x64/ptvr` uses two disposable Docker containers on a dedicated bridge. Have an amd64 `debian:bookworm-slim` image cached. The test uses host FFmpeg to create media and substitutes those fragments for actual cameras. Both peers must discover one another via multicast, search for a flat listing, receive the other feed intact and retire both listings. No hardware is exposed to the containers.
