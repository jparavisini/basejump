#ifndef BASEJUMP_CORE_H
#define BASEJUMP_CORE_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct BasejumpHandle BasejumpHandle;

/// Pixel layout of `BasejumpRawFrame.pixels`.
/// 0 = RGBA8, 1 = BGRA8 (macOS ScreenCaptureKit CVPixelBuffer kCVPixelFormatType_32BGRA)
typedef enum BasejumpPixelFormat {
    BASEJUMP_PIXEL_FORMAT_RGBA8 = 0,
    BASEJUMP_PIXEL_FORMAT_BGRA8 = 1,
} BasejumpPixelFormat;

typedef struct BasejumpRawFrame {
    const uint8_t *pixels;
    size_t pixels_len;
    uint32_t raw_width;
    uint32_t raw_height;
    uint32_t pixel_format;
    double display_origin_x;
    double display_origin_y;
    double logical_width;
    double logical_height;
    /// Optional UTF-8 JSON array of normalized Rect objects to black out.
    const char *redact_rects_json;
    /// Optional UTF-8 JSON AxFocusSummary object.
    const char *focus_json;
    /// Opaque pointer passed back to `free_frame`.
    void *frame_ctx;
} BasejumpRawFrame;

/// Callback vtable implemented by the native OS adapter (Swift on macOS).
typedef struct BasejumpPlatformVTable {
    void *user_data;

    /// Capture the active display. Returns 0 on success, 2 on abort, other on error.
    int32_t (*capture)(
        void *user_data,
        const char *excluded_apps_json,
        BasejumpRawFrame *out_frame,
        char **err_out
    );

    void (*free_frame)(void *user_data, BasejumpRawFrame *frame);

    /// Optional 1ms Accessibility lookup at global logical point (x, y).
    char *(*inspect_point)(void *user_data, double logical_x, double logical_y);

    /// Optional WCAG/Accessibility tree query in frontmost window.
    /// `query_json` is a serialized UiQuery; returns a JSON array of UiElement (or NULL on error/unsupported).
    char *(*query_ui_elements)(void *user_data, const char *query_json, char **err_out);

    /// Optional batch WCAG/Accessibility actuator (`ids_json` = JSON string array, `action` = "press"|"click"|"focus").
    /// Returns a JSON array of UiActItemResult on success, or NULL on error/abort (`*out_code` = 0 ok, 2 abort, 1 err).
    char *(*act_ui_elements)(
        void *user_data,
        const char *ids_json,
        const char *action,
        int32_t *out_code,
        char **err_out
    );

    /// Execute a PlatformAction serialized as JSON. Returns 0 on success, 2 on abort, 3 on soft takeover, other on error.
    int32_t (*execute)(void *user_data, const char *action_json, char **err_out);

    bool (*is_aborted)(void *user_data);
    void (*clear_abort)(void *user_data);

    /// Optional soft-takeover status (user moved mouse / typed during actuation -> resumable pause).
    bool (*is_takeover_paused)(void *user_data);
    void (*clear_takeover)(void *user_data);

    void (*set_hud)(void *user_data, const char *hud_json);

    /// Prompts user to confirm a destructive action. Returns true to allow, false to deny.
    bool (*confirm)(void *user_data, const char *confirm_json);

    /// Optional: play synthesized TTS WAV bytes (through AVAudioEngine for AEC).
    void (*play_wav)(void *user_data, const uint8_t *wav_bytes, size_t wav_len);

    /// Optional: immediately halt active TTS playback (barge-in or abort).
    void (*stop_playback)(void *user_data);

    /// Optional: notification when a non-blocking `spawn_background` subagent completes.
    void (*on_background_done)(void *user_data, const char *title, const char *result);

    /// Frees any C string allocated by the host callbacks (`err_out`, `inspect_point`).
    void (*free_string)(void *user_data, char *ptr);
} BasejumpPlatformVTable;

int32_t basejump_check_config(const char *config_path, char **err_out);

BasejumpHandle *basejump_create(
    const char *config_path,
    BasejumpPlatformVTable vtable,
    char **err_out
);

char *basejump_run_turn(
    BasejumpHandle *handle,
    const char *prompt,
    char **err_out
);

char *basejump_run_turn_opts(
    BasejumpHandle *handle,
    const char *prompt,
    bool skip_initial_vision,
    char **err_out
);

/// Feeds 16 kHz mono Int16 PCM samples into the Rust VAD + STT + conversation window pipeline.
/// Thread-safe to call concurrently while `basejump_run_turn` is executing on another thread:
/// supports live mid-task voice steering (`"steer"`), voice stop (`"abort"`), and voice
/// confirmation (`"confirm_decision"`).
/// Returns NULL when no utterance completed yet, or a heap-allocated JSON event string
/// freed via `basejump_free_string`.
char *basejump_push_audio_pcm(
    const BasejumpHandle *handle,
    const int16_t *samples,
    size_t len,
    const char *active_app_or_null,
    float *out_rms
);

bool basejump_has_stt(const BasejumpHandle *handle);
bool basejump_has_tts(const BasejumpHandle *handle);
bool basejump_should_use_aec(const BasejumpHandle *handle);
void basejump_set_tts_enabled(const BasejumpHandle *handle, bool enabled);
bool basejump_get_tts_enabled(const BasejumpHandle *handle);
void basejump_set_tts_voice(const BasejumpHandle *handle, const char *voice);
char *basejump_get_tts_voice(const BasejumpHandle *handle);
void basejump_set_assistant_name(const BasejumpHandle *handle, const char *name);
char *basejump_get_assistant_name(const BasejumpHandle *handle);
void basejump_set_coach_mode(const BasejumpHandle *handle, bool enabled);
bool basejump_get_coach_mode(const BasejumpHandle *handle);
void basejump_set_require_wake_word(const BasejumpHandle *handle, bool enabled);
bool basejump_get_require_wake_word(const BasejumpHandle *handle);
void basejump_set_standby(const BasejumpHandle *handle, bool enabled);
bool basejump_get_standby(const BasejumpHandle *handle);
void basejump_push_steering(const BasejumpHandle *handle, const char *text);
char *basejump_recent_actions(const BasejumpHandle *handle);
void basejump_voice_open_window(BasejumpHandle *handle);
void basejump_voice_reset_vad(BasejumpHandle *handle);
void basejump_set_media_playing(const BasejumpHandle *handle, bool playing);

void basejump_reset_session(BasejumpHandle *handle);
void basejump_destroy(BasejumpHandle *handle);
void basejump_free_string(char *ptr);

#ifdef __cplusplus
}
#endif

#endif // BASEJUMP_CORE_H
