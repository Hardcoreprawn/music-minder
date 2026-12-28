# Decoder acceptance fixtures

These are short synthetic tones, not recordings: the PCM source is 40 ms of
stereo 24-bit audio at 48 kHz, with left/right tones at 997/503 Hz. No third
party audio is included. `acceptance.wav` is the PCM source; the other fixtures
were encoded from it with FFmpeg 5.1.9 using its FLAC, ALAC, AAC, libmp3lame,
libvorbis, PCM, libopus, and WavPack encoders. The `unsupported.*` files check
that codecs without an enabled Symphonia decoder produce errors.

The source can be regenerated with:

```sh
ffmpeg -v error -f lavfi -i \
  'aevalsrc=0.25*sin(2*PI*997*t)|0.20*sin(2*PI*503*t):s=48000:d=0.04:c=stereo' \
  -map_metadata -1 -fflags +bitexact -flags:a +bitexact \
  -c:a pcm_s24le acceptance.wav
```

The checked-in encodings were generated from `acceptance.wav` with:

```sh
ffmpeg -v error -i acceptance.wav -map_metadata -1 -fflags +bitexact -flags:a +bitexact -c:a flac -sample_fmt s32 -bits_per_raw_sample 24 acceptance.flac
ffmpeg -v error -i acceptance.wav -map_metadata -1 -fflags +bitexact -flags:a +bitexact -c:a alac -f mp4 acceptance-alac.m4a
ffmpeg -v error -i acceptance.wav -map_metadata -1 -fflags +bitexact -flags:a +bitexact -c:a aac -b:a 96k -f mp4 acceptance-aac.m4a
ffmpeg -v error -i acceptance.wav -map_metadata -1 -fflags +bitexact -flags:a +bitexact -c:a aac -b:a 96k -f adts acceptance.aac
ffmpeg -v error -i acceptance.wav -map_metadata -1 -fflags +bitexact -flags:a +bitexact -c:a libmp3lame -b:a 128k acceptance.mp3
ffmpeg -v error -i acceptance.wav -map_metadata -1 -fflags +bitexact -flags:a +bitexact -c:a libvorbis -q:a 3 acceptance.ogg
ffmpeg -v error -i acceptance.wav -map_metadata -1 -fflags +bitexact -flags:a +bitexact -c:a pcm_s24be acceptance.aiff
ffmpeg -v error -i acceptance.wav -map_metadata -1 -fflags +bitexact -flags:a +bitexact -c:a pcm_alaw acceptance-alaw.wav
ffmpeg -v error -i acceptance.wav -map_metadata -1 -fflags +bitexact -flags:a +bitexact -c:a pcm_mulaw acceptance-mulaw.wav
ffmpeg -v error -i acceptance.wav -map_metadata -1 -fflags +bitexact -flags:a +bitexact -c:a libopus -b:a 64k unsupported.opus
ffmpeg -v error -i acceptance.wav -map_metadata -1 -fflags +bitexact -flags:a +bitexact -c:a wavpack unsupported.wv
```

Exact known PCM sample values for the 16/24/32-bit and sample-rate matrix tests
are generated in Rust alongside their expected normalized values, avoiding
encoder or signal-generator rounding ambiguity.

## Separate native-output validation

These are decoder/resampler acceptance tests, not evidence that a device can
play natively at 192 kHz or bit-perfectly. Hardware validation must separately:

- Record the actual CPAL stream format and device-reported rates, then run a
  192 kHz capture/playback on a device that advertises that rate. Check for
  underruns and verify captured frequency and duration; a successful software
  resample alone does not establish native 192 kHz output.
- Capture digital loopback against known 16-, 24-, and 32-bit PCM vectors with
  volume unity and no resampling. Compare samples with documented conversion
  tolerances; the current playback path uses f32/I16 device output and does not
  promise sample-exact 32-bit output.
- Exercise two applications simultaneously in shared mode, and test exclusive
  mode only if a future backend implements it. Record negotiated formats,
  mixing/resampling behavior, and whether other applications remain audible.
- Repeat on identified hardware/driver versions while monitoring callback
  underruns and Windows DPC/ISR latency. Record device, driver, buffer, and
  observed latency separately from decoder/resampler test results.
