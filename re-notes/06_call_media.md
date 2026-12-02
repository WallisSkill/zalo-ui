# Call Media Roadmap (Phase A)

## Status
- Signaling & ZRTP relay registration: working end-to-end (`401` → UDP `InitZRTP` `0x000B`/`0x000C` + `Echo` `0x0005` → `416` → `ring_ring status=0` → `answer status=0` → `408 answerack`), verified live 2026-10-28 (call `464564007`).
- ZRTP UDP keepalive: implemented and verified against live Zalo relay servers (`parse_zrtp_init_response` extracts `res=0`, `token`, and `"public_ip|public_port"`).
- Audio I/O: Phase 1 done — `src/audio.rs` provides `AudioHandle` (mic->speaker pass-through on a dedicated thread, Send-safe). Wired into call connect (AnswerCall accept + incoming "answer" status 0) and released on EndCall/timeout.
- Network media (`src/media.rs`, Opus/RTP over the call UDP socket): implemented and wired into `CallBridge`.

## Phase 2 plan
1. Encode captured mic PCM (16 kHz mono) with Opus (`opus` crate, 20 ms frames).
2. Packetize into RTP (payload type 111, standard Opus) and send to `rtp_ip` (from 401/416 response) over the existing UDP socket (or a new one bound to the relay port).
3. Receive RTP from relay, depacketize, Opus-decode, push to speaker via a jitter buffer.
4. Handle call teardown: send RTP BYE / ZRTP end packet, stop audio thread.
5. Add device selection + mute/unmute wiring to `SetMediaState` (12006 conf).

## Build notes
- `opus` crate builds `libopus` via CMake. On this machine CMake is too new; set
  `CMAKE_POLICY_VERSION_MINIMUM=3.5` before `cargo build`.
- `cpal` works on Windows (WASAPI) with default features.

## Files
- `src/audio.rs` — AudioHandle, device enumeration, pass-through.
- `src/call.rs` — PureRustCallState.audio field; audio started on connect.
- `src/bin/probe_audio.rs`, `src/bin/probe_call.rs` — dev diagnostics.

## Audio pipeline changes for #160 / #170 / #206 (2026-12-03, unit tests only; **not tried on a live call**)
Nothing on the wire changes: PT 112, `opus/16000/1`, 20 ms frames, 16 kHz RTP clock, same packet layout.
- Encoder (`new_call_opus_encoder`): 32 kb/s VBR (libopus default for 16 kHz mono is ~19 kb/s), complexity 10,
  voice signal, wideband cap, in-band FEC with 10 % expected loss. Opus packets are self-describing, so the peer needs
  no signalling for this. Effect on perceived quality vs official Zalo is unmeasured.
- Resampling: windowed-sinc polyphase resampler (`audio::SincResampler`) replaces nearest-neighbour decimation on the mic
  path (no anti-alias filter; 8-24 kHz folded into the voice band) and zero-order hold on the speaker path.
  Unit tests: 1 kHz passes with < 1 % RMS error, a 10 kHz tone at 48 kHz is removed when going to 16 kHz.
- Receive: decode buffer 120 ms (the peer advertises `maxFT: 60`; the old 20 ms buffer rejected every 40/60 ms packet),
  PLC for lost packets, FEC decode for the packet right before a gap, late/duplicate packets dropped (`OpusRx`).
- Playout: bounded queue with 60 ms prebuffer, fade-out on underrun, trim at 300 ms (`audio::PlayoutQueue`); the old
  output `Vec` was unbounded. Stats in `TXST` (`playout_underruns`, `playout_trims`, `playout_ms`, `opus_plc`, `opus_fec`).
- Devices: any cpal sample format (was f32-only, and a failure ended the whole media loop including video); the mic is
  reopened when the selection changes, when its stream errors (unplugged), or when it follows the system default and
  the default changes; the speaker follows the default device the same way. Enumeration runs on a never-exiting
  `audio-device-owner` thread: cpal's WASAPI enumerator lives in the COM apartment of the first thread that touches
  cpal, and that used to be a short-lived scan or media thread (#170 stale device list).
