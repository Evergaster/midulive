# Development

Requires stable Rust. macOS 14 or later is the complete platform; Linux is an in-progress port with Vulkan compositing and a CPU fallback pipeline.

Linux build dependencies (Debian/Ubuntu names) include `libpipewire-0.3-dev`, `libspa-0.2-dev`, `libpulse-dev`, `libv4l-dev`, `libwebkit2gtk-4.1-dev`, `libclang-dev`, `pkg-config`, and the Wayland/X11 development packages required by GPUI. Wayland screen capture needs a running PipeWire session, `xdg-desktop-portal`, a desktop portal backend, and a session manager such as `wireplumber`. X11 captures with `GetImage` and embeds the cursor through XFixes when available. For text overlays the Linux compositor can find an installed sans-serif font through `fc-match` (the `fontconfig` package). Vulkan compositing needs a working Vulkan driver. llvmpipe/lavapipe is enough for correctness tests. Hardware encoding uses Vulkan Video when available, with NVENC/OpenH264 fallbacks.

```sh
forge run --release          # run
forge test                   # tests, including UI tests in a headless window (run them in debug)
./scripts/bundle.sh          # build dist/Midulive.app, sign it and install it in /Applications
./scripts/package-linux.sh     # build dist/Midulive-X.Y.Z-linux-amd64.deb (Linux)
./scripts/make-icon.py       # regenerate the pixel-art icon (resources/AppIcon.icns)
./scripts/licenses.sh        # regenerate THIRD_PARTY_LICENSES.md after changing dependencies
./scripts/release.sh 0.2.0   # publish a release (see below)
```

`bundle.sh` signs with the **Developer ID Application** certificate in your keychain, or else the first code-signing identity (or `MIDULIVE_SIGN_IDENTITY`), so macOS keeps camera, mic and screen permissions between builds. If Midulive is open, the new build is installed as soon as you quit it.

## FastEnhancer microphone models

In **Settings → Audio**, enable **Noise reduction** and select a FastEnhancer model or **FastEnhancer Auto**. Auto tries installed presets in order, starting with Tiny, Base, and Small. Existing profiles default to RNNoise.

1. Install the CPU build of [ONNX Runtime 1.24 or later](https://github.com/microsoft/onnxruntime/releases) for your OS and architecture. Midulive detects `onnxruntime/libonnxruntime.so` (Linux) or `onnxruntime/libonnxruntime.dylib` (macOS) inside the profile at launch. To use a different installation, set `ORT_DYLIB_PATH` to the absolute path to its shared library.
2. Put the files you want from the [pinned 48 kHz model directory](https://github.com/nglmercer/nnnoiseless/tree/fe84adb2e6b839c6ff496ee9a215cf35ec7c0ba7/web/public/models) in the `models` subdirectory alongside your `config.json`. Tiny, Base, and Small together are 1.45 MB. The other six are about 2.09 MB each. The default profile is `${XDG_CONFIG_HOME:-~/.config}/midulive` on Linux and `~/Library/Application Support/Midulive` on macOS. If you set `MIDULIVE_CONFIG_DIR`, use that directory.

Midulive validates the weights against the preset's SHA-256 and uses RNNoise if the model or runtime fails. The settings panel shows the fallback. After fixing the setup, toggle noise reduction off and on to retry. Use the same launch environment for this headless check, which reports noise reduction and average mixer processing time per 1024-sample block:

```sh
forge run -- --selftest --noise-filter --noise-model auto
```

## Experimental local MCP

### Capture-only startup

On Linux, opt in for your local profile without adding any launch flags:

```sh
profile="${MIDULIVE_CONFIG_DIR:-${XDG_CONFIG_HOME:-$HOME/.config}/midulive}"
install -d -m 700 "$profile/mcp"
touch "$profile/mcp/capture-on-start"
codex mcp add midulive-capture -- "$PWD/target/debug/midulive" --mcp-capture
```

Reopen Midulive when it is not streaming or recording. Only `capture_canvas`
is available over the private Unix socket in this mode; nothing is captured
until requested. To turn it off, remove `"$profile/mcp/capture-on-start"` and
reopen Midulive. Use the same profile for Midulive and the Codex connector.
Without the marker, existing app launches are unchanged.

### Full scene control (explicit opt-in)

When you are ready to switch builds, close the current Midulive instance and open the experimental build with `--enable-mcp`. From the repository directory on Linux or macOS:

```sh
cargo build --locked
"$PWD/target/debug/midulive" --enable-mcp
```

In another terminal in the same directory, register the same binary as a [stdio server in Codex](https://learn.chatgpt.com/docs/extend/mcp?surface=cli) and start a new Codex session:

```sh
codex mcp add midulive -- "$PWD/target/debug/midulive" --mcp
```

Both processes use the same Midulive profile through a private Unix socket. If you use `MIDULIVE_CONFIG_DIR`, pass the same absolute path to the app and to `codex mcp add` with `--env MIDULIVE_CONFIG_DIR=/path/to/profile` before the final `--`.

- `get_state` lists scene and source IDs, the active scene, and each source's visibility and position.
- `get_info` reports the active scene, whether Midulive is streaming or recording, the connection state of enabled destinations, and whether the last MCP edit can be reverted.
- `capture_canvas` returns a PNG of the composed canvas directly in the MCP response. Use `{"canvas":"vertical"}` for the enabled vertical canvas. It defaults to `main` and can render a frame on demand with the window minimized. Captures use preview resolution or fit within 1280 pixels on the longest edge when the preview is hidden.
- `set_scene` switches scenes. `list_cameras` gives the device IDs you can set on a camera source with `update_source`.
- `add_source` creates camera, image, text or solid-color sources. `update_source` can rename, move, resize, hide or show any existing source, and edit the content of those four types.
- `update_sources` takes a scene ID and an `updates` array. Use one batch to hide one camera and show another in the same scene. Each entry accepts the same source fields as `update_source`. Repeat a source ID for changes to both canvases. If any entry fails, the scene keeps its previous state.
- `reorder_sources` takes a scene ID and every source ID in that scene, ordered from back to front. The last source paints on top. Order applies to both canvases and matches the array returned by `get_state`.
- `revert_changes` undoes the last MCP source edit or scene switch if it is still the most recent edit. A batch is one undo step. Check `can_revert_changes` in `get_info` to see whether it is available.

Layout coordinates are pixels from the top left. The default canvas is `main`. Pass `"layout": {"canvas": "vertical", "visible": false}` to hide a source on the vertical canvas. Changes go through the open app, are saved with its normal profile, and can affect the live output immediately. For example, ask Codex to show the list of scenes, then hide a named source on the main canvas.


### VA-API en Linux

Si están presentes los headers de `libavcodec` y `libavutil` al compilar, Midulive ofrece H.264 y HEVC vía VA-API. En Debian/Ubuntu los paquetes son `libavcodec-dev` y `libavutil-dev`. Para la BC-250, usa el driver VA-API instalado en el sistema.

```sh
LIBVA_DRIVER_NAME=bc250 MIDULIVE_VAAPI_DEVICE=/dev/dri/renderD128 forge run
```

`MIDULIVE_VAAPI_DEVICE` es opcional. Sin esa variable se prueban los render nodes DRM disponibles. El panel de GPU y el registro muestran el backend activo. El driver BC-250 puede elegir x264 para H.264 según su configuración y el control de bitrate.

## Linux port status

The Linux port keeps the same engine API and confines FFI/unsafe code to `crates/platform`:

- Implemented: V4L2 cameras (NV12/YUYV/MJPEG), PulseAudio/PipeWire-compatible microphone and monitor-source capture through CPAL, xdg-desktop-portal + raw PipeWire capture on Wayland, direct X11 display/window capture, Vulkan compositing (colored/textured/NV12 source quads, scaling, alpha blending, masks/borders/shadows and NV12 conversion) with CPU fallback, Vulkan Video, VA-API, and NVIDIA NVENC H.264/HEVC encoding when supported, OpenH264 H.264 fallback and SoundKit AAC. Browser sources use hidden/offscreen WebKitGTK snapshots, media-file playback decodes through external `ffmpeg`/`ffprobe` processes to NV12 video plus 48 kHz PCM audio, and camera/video background removal uses an embedded Apache-2.0 MediaPipe Selfie Segmenter ONNX model executed with tract. When Vulkan Video is available, Program compositing stays in GPU memory and the encoder consumes it without CPU readback; `--selftest` exercises composite → encode → record without UI.
- PipeWire negotiates shared memory (MemFd or MemPtr) for screen and window capture. Each capture frame is copied into application-owned memory before the PipeWire buffer is returned. Vulkan still composites and can pass the Program frame directly to Vulkan Video. The Linux preview reads back BGRA, keeps one atlas image per visible canvas, and limits eco preview to 960×540 (540×960 for vertical) without changing stream or recording resolution. X11 capture embeds the cursor through XFixes in standard true-color BGR visuals. NVENC remains an NVIDIA encoder fallback and receives CPU memory. The vendored `gpu-video` crate carries a workaround for NVIDIA driver 580 quality queries (see `vendor/gpu-video/MIDULIVE.md`).
- OpenH264 is a development fallback, not the licensing decision for a production codec. OpenH264 itself is BSD-licensed, but Cisco's patent-license promise applies to Cisco's prebuilt binaries; a self-compiled distributed binary needs separate legal review. Releases should prefer hardware encoding (currently Vulkan Video when the driver supports it or NVENC on NVIDIA) or load Cisco's official binary explicitly. Do not treat the current fallback as confirmation that patent obligations are covered.
- Portal capture stores restore tokens per source with user-only permissions in `~/.config/midulive/portal-restore-tokens/` on backends that support persistence. Set `MIDULIVE_PORTAL_PERSIST=0` to disable persistence. On Wayland, add a screen or window capture to open the desktop chooser. Use the source properties to choose again. `--selftest --display --secs 2` tests Wayland and X11 capture. Allow enough time to complete the chooser on Wayland. Browser/media capture remains CPU-copy based: WebKitGTK snapshots are copied into BGRA frames, although unchanged snapshots are not republished, and FFmpeg decodes media into NV12/PCM pipes with inactive decode processes suspended. Linux preview painting works through a CPU image copy rather than a shared GPU texture. Rounded/circular masks, borders, shadows and person cutout are implemented in both the Vulkan and CPU compositors; segmentation inference runs on CPU with tract and its fast mode processes at most alternate capture generations.
- Known rendering risk: in an Ubuntu 22.04 headless VM, GPUI on X11 selected llvmpipe/Vulkan and the window stayed transparent even though Wayland+Vulkan and X11+GL rendered correctly. The same X11/headless setup renders and interacts correctly when GPUI/wgpu selects the NVIDIA Tesla T4 Vulkan driver, so this now looks like an llvmpipe presentation compatibility issue rather than a general X11+Vulkan failure.

## Platform credentials

Twitch and YouTube sign-in need OAuth apps of your own. They are not in the code, so a fork can't present itself as this app. Put them in `.env.local` (ignored by git); `build.rs` embeds them at compile time:

```sh
MIDULIVE_TWITCH_CLIENT_ID=...
MIDULIVE_YOUTUBE_CLIENT_ID=...
MIDULIVE_YOUTUBE_CLIENT_SECRET=...
```

Environment variables with the same names work too, at build time or at run time. If you create `.env.local` after a build, `touch build.rs`.

- **Twitch**: register an app at [dev.twitch.tv/console/apps](https://dev.twitch.tv/console/apps) with client type **Public** (`http://localhost` works as redirect URL). Sign-in uses the OAuth device code flow.
- **YouTube**: create an OAuth client of type **Desktop app** in [Google Cloud Console](https://console.cloud.google.com/apis/credentials), enable **YouTube Data API v3** and add your account as a test user. The secret of a desktop client is not confidential. It can also be set in **Settings → Stream**. The live chat is polled (5 quota units per request, 10,000 a day by default): every 4 s while busy, up to 12 s when quiet.

## Releases

```sh
./scripts/release.sh 0.2.0       # build, sign, notarize and publish v0.2.0
./scripts/release.sh --dry-run   # only build and zip the current version in dist/
```

The macOS release is built and signed on the maintainer's Mac. Signing certificates and notarization credentials stay in the local keychain.

The release commit also runs the [Linux packaging workflow](../.github/workflows/release.yml). It runs the software selftest and uploads the `Midulive-X.Y.Z-linux-amd64.deb` and its checksum as workflow artifacts. `scripts/package-linux.sh` derives linked-library dependencies with `dpkg-shlibdeps` and keeps dynamically loaded Vulkan, X11, Wayland and PulseAudio backends explicit.

`release.sh` commits `chore(release): v0.2.0` and runs `scripts/package.sh`, which signs the app with the hardened runtime, notarizes it and staples the ticket. It then pushes the commit with the tag `v0.2.0` and creates the GitHub release with `Midulive-X.Y.Z-macos-arm64.zip`, its SHA-256 and notes grouped from the conventional commits since the previous tag. Last, it points the Homebrew cask in [midudev/homebrew-tap](https://github.com/midudev/homebrew-tap) (`Casks/midulive.rb`) to the new version and its SHA-256. If anything fails before the push, it undoes the release commit.

It needs, on that Mac:

- The **Developer ID Application** certificate, with its private key, in the login keychain.
- notarytool credentials in the keychain, saved once from an App Store Connect API key of the same team (the `.p8` can be deleted afterwards):

  ```sh
  xcrun notarytool store-credentials midulive --key AuthKey_XXXXXXXXXX.p8 --key-id XXXXXXXXXX --issuer <issuer-id>
  ```

  To use another profile name, set `MIDULIVE_NOTARY_PROFILE`.
- `MIDULIVE_TWITCH_CLIENT_ID` in `.env.local` (see above), and `gh` signed in with push access to `midudev/homebrew-tap`.

Without the certificate or the profile, `--dry-run` still builds an ad-hoc signed app, but `release.sh` refuses to publish it.

### How the app updates

The installed app asks GitHub for the latest release when it opens and every 6 hours (**Settings → General → Check for updates**, or **Midulive → Check for Updates…**). If it's newer, an **Update** button shows up in the title bar. Clicking it (never while streaming or recording) downloads the zip, checks its SHA-256 and requires the app inside to be signed by the same Developer ID team and notarized by Apple, so neither GitHub nor the network can slip in another app. The app then quits and relaunches itself with `--finish-update`, which waits for it to close, swaps the new bundle into place in one atomic step (`renamex_np`) and opens it. The swap happens only after the app quits because macOS revokes the permissions of a running app whose bundle changes on disk. If the app can't be replaced from where it is (translocated or not writable), the button opens the release page instead.

The profile remembers the last version that opened it (`last_version`). When a newer one opens it, the app reads the notes of every release in between from GitHub and shows them as a timeline, so skipping versions loses nothing. Profiles saved before that field existed count as coming from 0.4.0. Without network, it tries again the next time.

The download and verification have a network test (`cargo test -- --ignored downloads_and_verifies_the_latest_release`), and `MIDULIVE_UPDATE_FROM` (see Diagnostics) rehearses the whole update against the latest release.

## Website

[`web/`](../web) is the site at [midu.live](https://midu.live): plain HTML, CSS and JS, served by a static-assets Cloudflare Worker ([`web/cloudflare.config.ts`](../web/cloudflare.config.ts)). Cloudflare's Git integration (Workers Builds) publishes it on every push to `main` that touches `web/`. Preview it with any static server and publish it by hand with:

```sh
cd web && npx cf deploy .   # set CLOUDFLARE_ACCOUNT_ID if your login has several accounts
```

## Diagnostics

The app logs to `~/Library/Logs/Midulive/midulive.log` on macOS and `~/.local/state/midulive/midulive.log` on Linux (`MIDULIVE_LOG_DIR` to change it): streams starting and stopping, every destination's connections and reconnections, adaptive bitrate changes, devices and captures that reopen, and the exact thread and location of a crash. `MIDULIVE_CONFIG_DIR` uses an alternative settings folder.

`MIDULIVE_UPDATE_FROM=0.1.0` makes the app look for updates as if it were that version, to rehearse an update against the latest release.

`MIDULIVE_FAULTS` simulates failures to rehearse recovery (seconds after each capture starts; each happens once): `screen-stop`, `camera-stall`, `mic-stall`.

```sh
open -n -a /Applications/Midulive.app --env MIDULIVE_FAULTS=screen-stop=15,camera-stall=20,mic-stall=25
```

End-to-end test without the UI (composites, encodes, records and streams):

```sh
forge run -- --selftest --secs 5 rtmp://127.0.0.1:1935/live
forge run -- --selftest --list    # detected displays, windows, cameras and microphones
MIDULIVE_FRAME_TIMINGS=1 forge run --release -- --selftest --1080p60 --secs 10   # per-frame timings
./scripts/benchmark-linux.py --mode 1080p60 --secs 8                              # reproducible summary
./scripts/benchmark-linux.py --mode 1080p30 --secs 8 --display                    # with real X11/portal capture
```

Linux performance reference: on the same machine, compare steady-state frames after startup. A usable reference result should sustain the selected frame rate with no steady-state negative frame margins; at 1080p60 the frame budget is 16.7 ms. The benchmark reports fps, process CPU, average/p95 total and encoder-submit timings, negative margins and ffprobe packet/frame-rate validation. GPU/driver combinations differ, so treat the numbers as a regression reference rather than a cross-machine guarantee.

Measured on this VM (Tesla T4 driver 580.196.07, 8-core Xeon Platinum 8259CL, release build, HEVC through Vulkan Video with compositor→encoder zero-copy; process CPU 100% means one core):

| Workload | fps | CPU | total avg/p95 | encoder submit avg/p95 | steady margins | MP4 validation |
|---|---:|---:|---:|---:|---|---|
| Synthetic 1080p60 | 60.14 | 11.9% | 0.65/0.64 ms | 0.58/0.63 ms | minimum +2.82 ms, 0 negative | HEVC 1920×1080, 480 frames in 7.999 s |
| Real X11 capture 1080p30 | 29.97 | 97.6% | 6.37/15.40 ms | 0.49/0.69 ms | minimum +17.09 ms, 0 negative | HEVC 1920×1080, 240 frames in 8.000 s |

The X11 capture figure includes the direct CPU `GetImage` capture of a 2048×1536 root display. Before the integer/aligned copy optimizations and asynchronous encoder, the same X11 reference used 120.3% CPU with 21.01/43.98 ms total avg/p95 and negative steady-state margins; the remaining CPU cost is capture-side, not Vulkan Video submission.

Selftest options: `--hevc`, `--software`, `--flv`, `--camera`, `--mic`, `--display`, `--window <id>`, `--video <path>`, `--browser <url>`, `--effects`, `--remove-bg`, `--vertical`, `--late-vertical`, `--preview-vertical`, `--transition`, `--snapshot <file.png>`.

Long-running tests:

```sh
forge test --locked day_long_recording -- --ignored                        # 26 h of accelerated recording index
forge test --locked repeated_publications_release_native_sessions -- --ignored   # 50 stream/record start-stops
forge test --release ui_frame_costs -- --ignored --nocapture               # CPU per window repaint
```

## How it stays light

- On macOS, capture, compositing, preview and encoding share the same IOSurface buffers: video never goes through the CPU. The Metal compositor writes NV12, the format the encoder takes. On Linux, Vulkan compositing and Vulkan Video encoding now share the same wgpu device and the Program output stays in GPU memory; PipeWire captures into shared memory before composition.
- An unchanged scene isn't recomposited; a still web page doesn't count as a change.
- Expensive work only exists while used: the vertical encoder, person segmentation and each web page. With no preview, stream or recording, screen capture drops to 1 fps and the camera eventually stops.
- The preview renders at its on-screen size and pauses when the window is hidden. Window panels are cached views, so neither preview frames nor meters rebuild them (`vendor/gpui-pre` carries two GPUI performance patches, see its `MIDULIVE.md`).
- Text, countdowns and chat messages are rasterized with CoreGraphics, off the compositing thread.
- The RTMP/RTMPS client and MP4/FLV muxers live in Midulive. VA-API encoding uses libavcodec when available. Media-file playback on Linux optionally runs external `ffmpeg` and `ffprobe` processes for decoding.
- Chat clients and dropped destinations sleep until there is something to do.

## Architecture

```
src/
  config.rs            persistent settings (scenes, sources, destinations, output)
  i18n.rs              English / Spanish UI text
  engine/
    core.rs            compositing thread (two canvases, transitions), encoding, adaptive bitrate, stats
    compositor.rs      Metal → NV12 compositing on macOS; Vulkan/CPU compositing on Linux
    segment.rs         background removal with Vision
    browser.rs         browser source (offscreen WKWebView)
    devices.rs         ScreenCaptureKit (screen, window, audio) and AVFoundation (camera, mic)
    seams.rs           cross-platform capture-session, frame, video/audio-encoder and segmentation traits
    video_encoder.rs   VideoToolbox (H.264 / HEVC)
    enhanced.rs        Twitch Enhanced Broadcasting (multitrack Enhanced RTMP)
    audio.rs           mixer and AAC (AudioToolbox)
    rtmp.rs, flv.rs    RTMP(S) client, FLV / AMF0
    output.rs          multistream fan-out with reconnection
    recorder.rs        MP4 / FLV recording
  twitch/              OAuth (device code), Helix API, IRC chat, chat commands
  youtube/             OAuth (PKCE, local port), Data API, chat polling
  ui/                  GPUI interface
vendor/gpui-pre/       GPUI 0.3.12 with performance patches (see its MIDULIVE.md)
crates/platform/       safe wrappers over macOS frameworks and Linux APIs: all `unsafe` FFI lives here
```

The app crate has no `unsafe` code: `src/main.rs` declares `#![forbid(unsafe_code)]`. Everything that needs it (C calls, Objective-C methods `objc2` doesn't cover yet, delegates, `CVPixelBuffer` memory) lives in `crates/platform`, with a `SAFETY` comment on every block (`forge clippy -p midulive-platform -- -W clippy::undocumented_unsafe_blocks`).

## Translations

Every visible string carries both languages next to the code that uses it: `tr("Escenas", "Scenes")` for fixed text and `trf!("{n} fuentes", "{n} sources")` for formatted text. Tests run in Spanish. Logs and the `--selftest` / `--import-obs` command-line output are not translated.

## Third-party licenses

[`THIRD_PARTY_LICENSES.md`](../THIRD_PARTY_LICENSES.md) lists the licenses of every Rust crate in the app, the Lucide icons (ISC) and the trademark notice for platform logos; `bundle.sh` copies it into the app. Regenerate it with `./scripts/licenses.sh` (needs `cargo install --locked cargo-about --features cli`). `vendor/gpui-pre` is a copy of GPUI (Apache-2.0) with the changes described in its `MIDULIVE.md`.
