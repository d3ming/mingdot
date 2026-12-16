// Show-local keyword worker. stdin: 1 + 640 bytes of s16le, or 0 to reset.
// stdout: 0xA5 when ready, then one result byte per request (0 = none).
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include "c-api.h"

int main(void) {
    SherpaOnnxKeywordSpotterConfig c = {0};
    c.feat_config.sample_rate = 16000;
    c.feat_config.feature_dim = 80;
    c.model_config.transducer.encoder = "encoder.onnx";
    c.model_config.transducer.decoder = "decoder.onnx";
    c.model_config.transducer.joiner = "joiner.onnx";
    c.model_config.tokens = "tokens.txt";
    c.model_config.provider = "cpu";
    c.model_config.num_threads = 1;
    c.keywords_file = "keywords.txt";
    c.keywords_score = 2.5f;
    c.keywords_threshold = 0.18f;
    c.num_trailing_blanks = 1;
    c.max_active_paths = 4;

    const SherpaOnnxKeywordSpotter *spotter = SherpaOnnxCreateKeywordSpotter(&c);
    if (!spotter) return 1;
    const SherpaOnnxOnlineStream *stream = SherpaOnnxCreateKeywordStream(spotter);
    if (!stream) {
        SherpaOnnxDestroyKeywordSpotter(spotter);
        return 1;
    }
    if (putchar(0xA5) == EOF || fflush(stdout) != 0) return 1;

    uint8_t raw[640];
    float pcm[320];
    int status = 0;
    for (int op; (op = getchar()) != EOF;) {
        int hit = 0;
        if (op == 0) {
            SherpaOnnxResetKeywordStream(spotter, stream);
        } else if (op == 1 && fread(raw, 1, sizeof(raw), stdin) == sizeof(raw)) {
            for (int i = 0; i < 320; ++i) {
                uint16_t word = raw[2*i] | ((uint16_t)raw[2*i+1] << 8);
                pcm[i] = (int16_t)word / 32768.f;
            }
            SherpaOnnxOnlineStreamAcceptWaveform(stream, 16000, pcm, 320);
            while (SherpaOnnxIsKeywordStreamReady(spotter, stream)) {
                SherpaOnnxDecodeKeywordStream(spotter, stream);
                const SherpaOnnxKeywordResult *r = SherpaOnnxGetKeywordResult(spotter, stream);
                if (!r) { status = 1; break; }
                if (strcmp(r->keyword, "hey_selene") == 0) hit = 1;
                if (strcmp(r->keyword, "hello_meta") == 0) hit = 2;
                if (strcmp(r->keyword, "hey_meta") == 0) hit = 3;
                SherpaOnnxDestroyKeywordResult(r);
                if (hit) {
                    SherpaOnnxResetKeywordStream(spotter, stream);
                    break;
                }
            }
        } else {
            status = 1;
        }
        if (status || putchar(hit) == EOF || fflush(stdout) != 0) { status = 1; break; }
    }
    SherpaOnnxDestroyOnlineStream(stream);
    SherpaOnnxDestroyKeywordSpotter(spotter);
    return status;
}
