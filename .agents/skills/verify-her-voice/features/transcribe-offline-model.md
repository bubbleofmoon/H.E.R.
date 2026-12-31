# Offline model transcription

## Sub-features

Exercise real SenseVoice initialization, SILK decoding to 16 kHz mono PCM, structured response fields and elapsed time. See `her-voice/src/silk.rs`, `sherpa.rs` and `engine.rs`.

## How to get to it (user POV)

Launch with `--model-dir` pointing directly at approved offline `model.int8.onnx` and `tokens.txt`. Confirm `modelReady` in doctor. Run `node $tool drive --state $state --feature transcribe-offline-model`.

## Driving it with HTTP and raw TCP

POST a generated 100 ms mono PCM WAV as `audio/wav` and expect 400 `invalid_silk`. Then POST `application/octet-stream` with the optional leading byte 2, `#!SILK_V3`, fifty zero-length little-endian packets and the signed -1 terminator. The decoder produces one second of loss-concealment audio. The private model copy excludes optional Silero VAD, so the real recognizer receives the decoded samples.

Require 200 and a JSON object with string `text`, optional canonical `emotion` and optional nonempty distinct `events`. Check the 16 KiB reply cap and record client latency within the 30-second client deadline.

## Gotchas

WAV is a negative control. Silence can produce empty text. There is no server timing field or accuracy assertion. The decoder caps output at the configured seconds. Without the real engine and weights this drive records `blocked` and exits 2.
