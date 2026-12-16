# Echo Show 5 keyword worker

The Show's mingdot client (in the TECHO5 fork, `echod/internal/feature/mingdot`)
feeds 20 ms frames of 16 kHz audio to this worker and starts a call on a hit.

- `kws.c`: the worker. stdin takes `1` plus 640 bytes of s16le PCM, or `0` to
  reset; stdout sends `0xA5` when ready, then one result byte per request
  (0 none, 1 `hey_selene`, 2 `hello_meta`, 3 `hey_meta`).
- `keywords.txt`: the phrases, as tokens of the model below.

## Build

Link against the `sherpa-onnx-v2.0.4-linux-arm-gnueabihf-shared` C library
release with Zig:

```sh
zig cc -target arm-linux-gnueabihf.2.36 -mcpu=cortex_a53 -O2 \
  -I<sherpa-onnx>/include/sherpa-onnx/c-api -L<sherpa-onnx>/lib \
  -lsherpa-onnx-c-api -o kws kws.c
```

The model is upstream `sherpa-onnx-kws-zipformer-gigaspeech-3.3M-2024-01-01`
(`*int8.onnx` renamed to `encoder.onnx`, `decoder.onnx`, `joiner.onnx`, plus
`tokens.txt`). The worker runs from its own directory with a private loader and
libraries (Debian Bookworm armhf), so it does not touch the Show's libc.

## Changing phrases

Edit `keywords.txt`, then run the phrase and confusable-negative recordings
against the ARM worker on the Show before deploying. Scores differ between
inference builds, so a desktop run is not an acceptance test.
