// C ABI over Signalsmith Stretch (MIT, vendor/signalsmith-stretch: the copy
// FastPlay uses, version 1.3.2 with FastPlay's MSVC fix in its linear
// library). Used by src/timepitch.rs. Every entry point catches exceptions
// (allocation failure), since none may unwind into Rust.

// The vendored linear library calls std::memcpy without including <cstring>;
// MSVC and libc++ pull it in transitively, libstdc++ (Linux) does not.
#include <cstring>

#include "signalsmith-stretch.h"

#include <new>

namespace {
using Stretch = signalsmith::stretch::SignalsmithStretch<float>;

// Fixed seed: the same settings give the same result every time.
const long kSeed = 0x5eed;
}  // namespace

extern "C" {

// quality 0: presetDefault (FastPlay's default); 1: presetCheaper; 2: custom
// block and interval lengths in frames (the caller keeps them sane). The
// split-computation option is off in every case: it only spreads the CPU
// load for realtime use, at the cost of an interval more latency. Null on
// failure.
void* fe_ss_create(int channels, float sample_rate, int quality, int block_samples, int interval_samples) {
    try {
        Stretch* s = new Stretch(kSeed);
        if (quality == 1) {
            s->presetCheaper(channels, sample_rate, false);
        } else if (quality == 2) {
            s->configure(channels, block_samples, interval_samples, false);
        } else {
            s->presetDefault(channels, sample_rate, false);
        }
        return s;
    } catch (...) {
        return nullptr;
    }
}

void fe_ss_destroy(void* s) { delete static_cast<Stretch*>(s); }

// Tonality limit as a fraction of the sample rate; 0 = none (FastPlay's "auto").
int fe_ss_set_transpose(void* s, float factor, float tonality_limit) {
    try {
        static_cast<Stretch*>(s)->setTransposeFactor(factor, tonality_limit);
        return 1;
    } catch (...) {
        return 0;
    }
}

// Formants moved by `semitones`; with `compensate`, also corrected for the
// pitch change (setFormantSemitones), so voices keep their character.
int fe_ss_set_formants(void* s, float semitones, int compensate) {
    try {
        static_cast<Stretch*>(s)->setFormantSemitones(semitones, compensate != 0);
        return 1;
    } catch (...) {
        return 0;
    }
}

int fe_ss_output_seek_length(void* s, float playback_rate) {
    return static_cast<Stretch*>(s)->outputSeekLength(playback_rate);
}

// Pre-roll: `length` frames from the start, so the first output of process()
// lines up with the first input frame.
int fe_ss_output_seek(void* s, const float* const* inputs, int length) {
    try {
        static_cast<Stretch*>(s)->outputSeek(inputs, length);
        return 1;
    } catch (...) {
        return 0;
    }
}

int fe_ss_process(void* s, const float* const* inputs, int in_frames, float* const* outputs, int out_frames) {
    try {
        static_cast<Stretch*>(s)->process(inputs, in_frames, outputs, out_frames);
        return 1;
    } catch (...) {
        return 0;
    }
}

// The rest of the output: what the stretcher holds back (its latency).
int fe_ss_flush(void* s, float* const* outputs, int out_frames, float playback_rate) {
    try {
        static_cast<Stretch*>(s)->flush(outputs, out_frames, playback_rate);
        return 1;
    } catch (...) {
        return 0;
    }
}

}  // extern "C"
