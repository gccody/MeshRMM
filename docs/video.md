# Video

How a remote screen gets from the device to the viewer. The code is in
`agent/windows/remote-screen` (Windows capture and encoding),
`agent/src/remote/macos` (macOS capture and encoding), `agent/src/remote`
(sending and rate control) and `remote/src/platform` (decoding and
presentation).

## Data path

```text
Capture (BGRA D3D11 texture)
  -> D3D11 video processor (pooled NV12 4:2:0 or AYUV 4:4:4 texture)
  -> Media Foundation hardware H.265 or H.264 encoder
     (final fallback: CPU NV12 conversion -> Microsoft's software H.264 encoder)
  -> latest encoded frame slot
  -> paced 12 KiB fragments on the video data channel
  -> latest-only reassembly
  -> presentation
       Windows: Media Foundation decoder (DXGI surface) -> D3D11
       macOS:   AVSampleBufferDisplayLayer -> Core Animation/AppKit window
```

Every stage keeps only the newest frame. A slow network or decoder costs
frames, never latency.

Encoded video has to cross CPU memory to be packetized and fed to the
decoder. Apart from that, single-monitor Windows capture and decoding keep
full-size images in D3D11 textures, and the macOS viewer hands compressed
samples to `AVSampleBufferDisplayLayer` without making a CPU image.

A Mac Agent captures with ScreenCaptureKit and encodes with VideoToolbox; see
[macOS Agent](macos-agent.md). A Linux Agent captures through the session's
display server and converts frames to YUV: on the CPU from shared memory,
or, on GNOME or KDE Plasma on Wayland and at a login screen read from the
display controller, on the GPU from DMA-BUFs, into NVENC's CUDA memory,
into VA-API's surfaces, or back into memory for OpenH264; All displays on
Wayland is drawn together from each monitor's stream on the CPU. It encodes them with NVENC on an NVIDIA GPU, H.265 or H.264 in 4:2:0 or 4:4:4 at
up to 60 frames a second, with VA-API on an Intel or AMD GPU, H.265 or H.264
in 4:2:0 at up to 60, or otherwise H.264 4:2:0 in software with OpenH264, at
up to 30; see [Linux Agent](linux-agent.md) and
[platform parity](platform-parity.md#remote-session-video).

## Capture on Windows

- **One unrotated monitor:** DXGI Desktop Duplication. Unlike
  Windows.Graphics.Capture it reports when Windows switches the visible
  desktop, so the LocalSystem capture helper can follow the user to the
  sign-in screen, the lock screen and UAC prompts without dropping the
  session.
- **A rotated monitor, or All displays:** GDI, with one CPU-to-GPU upload per
  frame, because rotated monitors and monitors on different GPUs then share
  one desktop coordinate space. Its frame rate can be lower.
- **The background desktop:** window capture; see
  [background mode](background-mode.md#capture).
- **A console-mode Agent** (`--console`, for development) uses
  Windows.Graphics.Capture.

Capture and the asynchronous Media Foundation encoder share a protected
D3D11 device. A blocking `AcquireNextFrame` can hold the driver's device lock
while it waits for the screen to change, which starves the encoder: at
2560×1440 this once cut HEVC output to 10–14 FPS while capture ran at 60. So
capture polls with a zero timeout and sleeps 1 ms outside the graphics
driver. Keep it that way.

Three things that compilation does not catch, found on real hardware:

- A portrait monitor's DXGI texture keeps its native orientation. Don't
  compare its height with the rotated desktop height.
- GDI upload textures need a render-target binding as well as a
  shader-resource binding, or some GPUs reject them as video-processor
  input.
- Some encoders reject the `IsModifiable` probe for the one-shot keyframe
  command. Set the value directly, as a `VT_UI4`.

The Agent streams the display's real resolution, cropped by at most one row
or column for NV12, at 60 FPS by default. A Linux Agent scales a display down
to fit its encoder's largest picture: what NVENC or VA-API reports, or
3840 × 2160 for OpenH264. On a slow network Auto and Smooth also scale the
picture down (see [Quality and rate control](#quality-and-rate-control)).

## Codecs and negotiation

The viewer advertises the codec and chroma profiles it can decode: those with
a hardware decoder, plus H.264 4:2:0, which it can always decode in software.
The Agent prefers H.265 within the chosen chroma mode, then falls back
through the profiles both ends support if an encoder or playback fails to
start. H.264 4:2:0 comes last.

- **4:2:0** is the bandwidth-efficient default.
- **4:4:4** keeps text crisp. It needs a GPU driver with an AYUV and
  High 4:4:4 or RExt hardware path at both ends; the viewer disables the
  choice otherwise. The macOS viewer advertises 4:2:0 only, and Mac Agents
  encode 4:2:0 only. Linux Agents encode 4:4:4 only with NVENC, on GPUs that
  have it. The Linux viewer advertises H.264 4:2:0 only. The browser viewer
  advertises the profiles its WebCodecs says it decodes, H.264 4:2:0
  always.

The hardware encoders run a streaming configuration: CBR, real-time and
low-latency modes, no B-frames or reordering, a short recovery GOP, a buffer
of about one frame with a 16 KiB floor, a speed-biased quality setting and an
optional maximum-QP guard. Sequence headers go with every keyframe, so a
viewer can start decoding at any of them.

A keyframe that must fit in so few bits rounds colors coarsely, which shows
most where they are faint: a dark gray desktop flashed pink until the next
frames repaired it, in bands. NVENC therefore runs with adaptive
quantization, and quantizes color more finely than brightness.

When the device replaces its stream (another display, codec or size), the
Windows viewer keeps its window and rebuilds only what the new stream needs
(`remote/src/stream_reset.rs`).

A scaled stream's `VideoFormat` carries both the encoded size (`width`,
`height`) and the full size (`source_width`, `source_height`). Viewers size
their windows from the full size, so a stream scaled down for the network
keeps its window and is drawn larger. Pointer and annotation positions are
normalized to the display, so scaling does not move them. The Agents scale
where they capture: ScreenCaptureKit on a Mac, the D3D11 video processor on
Windows (a bilinear CPU pass in front of the software encoder), and the
Linux Agent's GPU or CPU conversion.

## Quality and rate control

Quality is chosen in the viewer, separately from chroma: a preset and an
optional bandwidth limit (10, 5, 2 or 1 Mbps) for a metered link. A preset
does not name a bitrate. It sets how many bits each pixel of a frame gets and
which frame rates the stream may use, so the ceiling follows the picture
size and frame rate:

| Preset | Bits per pixel per frame | Frame rates | 1080p ceiling | Lowers its frame rate | Scales down |
|---|---|---|---|---|---|
| Auto (default) | 0.10, at least 0.04 | 10 to 60 | 12.4 Mbps at 60 FPS | below about 5 Mbps for 60 FPS | at 15 FPS, below about 1.2 Mbps |
| Sharp | 0.20, at least 0.10 | 5 to 30 | 12.4 Mbps at 30 FPS | below about 6 Mbps for 30 FPS | never |
| Smooth | 0.08, at least 0.02 | 30 to 60 | 10 Mbps at 60 FPS | below about 2.5 Mbps for 60 FPS | at 30 FPS, below about 1.2 Mbps |

Each preset steps down through shapes: a frame rate and a scale. Auto at
1080p60 goes 60, 30, 20 and 15 FPS at full size, then 15 FPS at 75% and 50%
of each side, then 10 FPS at 50%. Smooth goes 60 and 30 FPS at full size,
then 30 FPS at 75% and 50%. Sharp keeps every pixel and only lowers its
frame rate. A shape's minimum rate is the preset's minimum bits for each
pixel it encodes, so a 75% picture needs 9/16 of the full one's. The plan's
floor is a quarter of the lowest frame rate's minimum at full size.

The highest frame rate is the Agent's configured one when that is lower than
the preset's. The ceiling is also capped by the Agent's configured bitrate,
the bandwidth limit and 40 Mbps. Capture control makes this plan
(`RatePlan` in `agent/src/remote/bitrate.rs`) for each stream and makes it
again when the picture size or quality changes; a 4K display gets four times
the ceiling of a 1080p one.

Below the ceiling the Agent adapts (`agent/src/remote/bitrate.rs`):

- **Pacing.** An encoder's CBR is a target, not a limit, so fragments are
  paced at the ceiling less the audio being sent.
- **Congestion** is judged from how long the video channel's buffer would
  take to drain at the current bitrate (50 ms to drain, 150 ms congested),
  not from byte counts, so every preset responds alike.
- **H.264** changes bitrate live, with additive increase and multiplicative
  decrease.
- **H.265** changes bitrate by restarting the encoder one step down or up
  (100, 70, 50, 35 or 25% of the ceiling). Several hardware HEVC encoders
  accept a live bitrate change and then die, so they are never asked for
  one. A restart costs a keyframe, so steps need sustained congestion and are
  spaced apart. The steps go down by 30% at a time to the plan's floor.
- **Delivered rate.** While video stays queued, the network sets the pace,
  so the sender measures what it carried over the last second (bytes sent
  less the growth of the queue). A congested cut goes to at most 90% of
  that, so a link that suddenly drops to a fraction of the bitrate is matched
  in one step instead of several. Once the queue empties the measure starts
  again: a still screen sends little, and that says nothing about the link.
- **Frame rate and scale.** When the bitrate stays below what the stream's
  shape needs for 2 seconds, the stream restarts at the richest shape the
  bitrate supports, so each encoded pixel keeps enough bits to stay legible. A keyframe can queue for a moment and
  cut the bitrate once; the wait lets the bitrate recover from that first.
  Every restart, including a quality or display change, is followed by 3
  seconds without another step down. It steps back up only after the bitrate has had 25% headroom for
  10 seconds, waits twice as long after a step up that failed, and never
  steps up while recording.

## Pausing while minimised

The viewer sends `SetVideoPaused` when no window of the session has shown the
video for two seconds, and sends it again with `paused: false` as soon as one
does (see [minimised viewer](remote-sessions.md#minimised-viewer)). It holds
the pause while recording. It also holds it until the connection has
presented a frame, so a reconnect while minimised streams until the first
picture and then pauses again. Each connection starts unpaused.

The Agent handles the message once, in capture control
(`agent/src/remote/transport/capture_control.rs`). Pausing stops the stream:
the frame slot moves to a new stream id, so no stale frame is sent, and the
platform stops capturing and encoding without ending its helpers:

- **Windows service:** the desktop's LocalSystem capture helper stays
  running and stops its capture and encoder. A helper launch costs a process,
  a desktop attach and a D3D11 device, so a minimise and restore should not
  pay it. The helper keeps its border and is still checked for desktop
  switches and exit; its background-stall check is off while paused.
- **Console-mode Agent:** the Windows.Graphics.Capture streamer stops; the
  indicator and border stay.
- **macOS:** the session helper stays running and stops its ScreenCaptureKit
  stream and encoder, keeping its borders. A helper must be launched into the
  user's GUI session, so it is kept. If another session takes the console while
  paused, the session moves to that session's helper without starting capture.
- **Linux:** capture and encoding stop and the display server connection
  stays.

While paused, keyframe requests, quality, chroma, cursor-capture and display
changes are recorded without restarting capture, and the next start uses
them. The desktop poll still watches for desktop switches, a helper that
exits, and display list changes, which it sends as usual.

Resuming starts capture again as a new stream, so the first frame is a
keyframe, and sends the current display configuration first. The pointer
shape and position come from input, not capture, so they keep updating while
paused. The timers that would read a pause as a fault ignore it:

- The video sender's 10 second wait for a stream's first keyframe counts only
  time not paused.
- No keyframe is requested and no stall is recovered while paused, and the
  viewer sends no keyframe requests while it has asked for a pause.
- Adaptive bitrate and the H.265 restart ladder start measuring healthy and
  congested time again after a pause, so the idle stretch does not count as
  headroom for a step up.
- The viewer's 30 second "no video" check is unchanged. It only runs while
  the connection has no presented frame, and then the viewer asks for the
  video to resume.

## Software fallback

Software H.264 4:2:0 is the last resort at both ends.

- **Agent.** With no GPU, or one that cannot convert or encode the stream,
  the Agent copies frames to the CPU, converts them to NV12 and encodes with
  Microsoft's software H.264 encoder transform, at up to 30 FPS. Safe Mode
  always uses this path: Windows loads no GPU vendor driver and disables
  Media Foundation there, so the Agent creates the transform directly through
  COM. See
  [restart and Safe Mode](maintenance-controls.md#restart-and-safe-mode).
  A Linux Agent without NVENC or VA-API, or whose hardware encoder failed
  on the profile, encodes with the bundled OpenH264 at up to 30 FPS
  (`agent/src/remote/linux/encoder.rs`).
- **Windows viewer.** Without an H.264 hardware decoder transform it uses
  Microsoft's H.264 decoder, which decodes with DXVA when the GPU can and in
  software otherwise. NVIDIA drivers register no hardware decoder transform,
  so this is their GPU path. Without a D3D11 hardware video device the viewer
  renders with WARP.
- **macOS viewer.** VideoToolbox decodes H.264 in software when there is no
  hardware decoder.
- **Linux viewer.** It always decodes with the bundled OpenH264, on a thread
  of its own that keeps only the newest picture, and draws the three planes
  with wgpu (Vulkan, or OpenGL ES where there is no Vulkan driver), which
  converts them to RGB in a shader
  (`remote/src/platform/linux/decoder.rs`, `video.rs`).

Startup still fails, with an error that says why, when neither path exists,
for example on a Windows N edition without the Media Feature Pack.

## Computers without a monitor

A computer with no monitor connected has no desktop to capture. When a
session finds the console in that state, the Agent adds a virtual monitor
and streams it. Its size is a viewer preference, 1280 × 720 by default,
under **Display** in the Windows viewer's settings and **Remote computer** in
the macOS and Linux viewers' session menus. Changing it resizes a connected
computer's virtual monitor at once. The setting does nothing while a real
monitor is connected, and viewers show it whatever the device's platform.
The display menu names the monitor **Virtual display** on macOS and Linux.

### Windows

The Agent adds the monitor through
[SudoVDA](https://github.com/SudoMaker/SudoVDA), an Indirect Display Driver
bundled in the Agent executable (`agent/assets/sudovda`).

- The Agent installs the driver the first time a computer needs it, trusting
  SudoMaker's code-signing certificate in the machine's `Root` and
  `TrustedPublisher` stores. If another application already installed
  SudoVDA, the Agent uses that copy.
- Uninstalling the Agent removes only what the Agent installed.
- The virtual monitor lasts until the session ends.
- The bundled driver is x64 only, and Windows on ARM64 loads only ARM64
  drivers, so the ARM64 Agent has no virtual monitor of its own. It uses an
  ARM64 SudoVDA that another application installed.

### macOS

The session helper adds the monitor with CoreGraphics' `CGVirtualDisplay`
classes (`agent/src/remote/macos/virtual_display.rs`). They are private but
long stable; DeskPad, BetterDisplay and Chromium's display tests use them the
same way. Nothing needs installing. A macOS without them fails the session
with an error that says so.

- A Mac counts as having no monitor when Quartz lists no connected display
  (`CGGetOnlineDisplayList`); a display that is only asleep still counts.
- The display shows one pixel a point, not Retina, at 60 Hz. A new size is
  applied to the same display.
- It lasts until the remote session ends or the session helper exits: macOS
  removes a virtual display once nothing holds it.
- This has been built and linted, but not run on a Mac without a display:
  the Mac it was tested on is a laptop, which has its built-in display
  whenever it's open. With its lid closed, macOS 27.2.1 added a display of
  its own, which the Agent captured instead.

### Linux

What adds the monitor depends on the session's compositor, and every case
needs a graphical session to add it to.

| Session | Virtual monitor | Lasts |
|---|---|---|
| GNOME on Wayland (GNOME 40 and later) | Mutter's `org.gnome.Mutter.ScreenCast` `RecordVirtual` | as long as the stream |
| KDE Plasma on Wayland (5.24 and later) | KWin's `zkde_screencast_unstable_v1` `stream_virtual_output`, named `Virtual-MeshRMM` | as long as the stream |
| sway 1.5 and later | a headless output from sway's `create_output` IPC command | until the session ends |
| Other wlroots compositors, such as Hyprland | none | |
| X11 | none | |

- **GNOME** makes the monitor at the size the PipeWire stream settles on, so
  the Agent's stream offers only the chosen size
  (`agent/src/remote/linux/capture/mutter.rs`, `pipewire.rs`). Mutter removes
  the monitor when the screencast stops, so pausing the video or anything
  else that starts a new stream removes it and adds it again, and windows
  move with it. Mutter's virtual monitors, its vendor `MetaVendor` and
  product `Virtual remote monitor`, don't count as monitors when the Agent
  decides whether to add one. GNOME still refuses capture at its login
  screen, monitor or not.
- **KDE** likewise removes the output when the stream closes.
- **sway** adds `HEADLESS-`*n* beside its DRM outputs, which wlr-screencopy
  captures like any other; the Agent gives it the chosen mode over sway's
  IPC socket (`SWAYSOCK`, which helpers take from the session) and removes it
  with `output … unplug` when the session ends. sway before 1.8 has no
  `unplug`, so its headless output stays until sway restarts. wlroots has no
  protocol that adds an output: `wlr-output-management` configures the
  outputs there are, and a compositor's headless backend is its own to
  start. Hyprland's own `hyprctl output create headless` is not used.
- **X11** cannot add a monitor: RandR's `--setmonitor` names part of an
  existing screen and can't create a CRTC, and a dummy video driver is the X
  server's configuration. An X server with no monitor still has a screen,
  which the Agent captures at the size X gave it.
- **Without a graphical session**, such as a computer at a text console or a
  display manager that started no greeter, there is nothing to add a
  monitor to, and the Agent does not start a session itself: that would
  sign a user in, or run a greeter, on the Agent's own authority.
- The GNOME path is tested against a headless GNOME Shell 50, which the
  ignored test `remote::linux::capture::tests::a_session_without_a_monitor_streams_a_virtual_one`
  runs in. KDE and sway have not been run.

## Measuring

Periodic Agent capture statistics include capture FPS, stream FPS,
rate-limited frames, `frames_encoder_busy`, `mean_encode_us`, and `switch_ms`
for a capture reconfiguration. The hardware tests and the capture benchmark
are listed under [development](development.md#hardware-and-desktop-tests).

### Latency

Each viewer's diagnostics overlay (F12) shows where a frame's delay comes
from. Every line gives two numbers in milliseconds, over the frames shown in
the last ten seconds: the typical one (the median) and the 95th percentile. A
still screen keeps the numbers of its last frames, and `--` means not known.
The native viewers also log them every 30 seconds, as `video latency
statistics`.

| Stage | From | To |
|---|---|---|
| Capture and encode | the Agent has the picture from the desktop | it is encoded |
| Send queue | it is encoded | the Agent starts to send it |
| Network, one way | the Agent starts to send it | its last packet arrived |
| Round trip | a clock probe leaves the viewer | its answer arrived, less the time the device took |
| Queue | its last packet arrived | the decoder is given it |
| Decode | the decoder is given it | the picture is out |
| Present | the picture is out | it was handed to the desktop, or drawn |
| Capture to present | the Agent has the picture | it was handed to the desktop, or drawn |

The network's one-way time and the total start on the device's clock and end
on the viewer's, so they are **estimates**. Once a second the viewer sends its
clock on the control channel (`ClockSync`) and the Agent answers with its own.
A message can't arrive before it was sent, which bounds how far apart the
clocks are; the exchanges with the least delay bound it closest, and the
bounds widen by 200 µs a second for drift. The overlay shows how wrong the
middle of them can be ("within 0.4"). Until the first answer both are `--`.
The clocks are each computer's monotonic ones, so setting the time of day
changes nothing, and a computer that slept starts the estimate over.

A frame's time on the network includes sending all of it, so a large frame on
a slow link takes longer than half the round trip. The probes share the
connection with the video, so the round trip includes the wait behind it.

Not measured:

- What happens before the Agent has the picture (the device's desktop drawing
  it and handing it over) and after the viewer hands it to its desktop (the
  compositor and the monitor). A camera pointed at both screens would show
  more than the total here.
- **macOS viewer:** decoding and presenting. The system does both in one
  step and doesn't say when, so the total ends when the frame is handed to
  it: "Capture to decoder".
- **Browser viewer:** the wait for the decoder apart from decoding, and when
  the browser shows what it drew. `requestVideoFrameCallback` reports that
  only for video elements, and the viewer draws on a canvas, so its total is
  "Capture to drawn". The browser's own round trip is shown as ICE RTT.

Compiling proves the API calls fit together. It says nothing about a real
GPU, a two-machine ICE path or TURN; don't infer performance from a build.
