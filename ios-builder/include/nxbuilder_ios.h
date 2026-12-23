#ifndef NXBUILDER_IOS_H
#define NXBUILDER_IOS_H

#include <stdbool.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/// Progress callback invoked from background worker threads during an on-device build.
/// `event_json` is a UTF-8 JSON object:
///   {"stage":"extract|rewrite|shaders|framework|pack","step":"...","done":0,"total":100,"fraction":0.5,"message":"..."}
typedef void (*nxbuilder_progress_cb)(const char *event_json, void *user_ctx);

/// Returns a static NUL-terminated version string for the embedded builder core.
const char *nxbuilder_version(void);

/// Inspects a Switch 1 NSP/XCI/NSZ folder or Switch 2 NUP/dump path.
/// `request_json`: {"input_path":"...","keys_path":"..." (optional),"profiles_dir":"..." (optional)}
/// On success returns 0 and sets `*out_json` to a heap-allocated UTF-8 JSON string (free with `nxbuilder_free_string`).
/// On failure returns non-zero and sets `*out_err` to a heap-allocated UTF-8 error message.
int32_t nxbuilder_inspect(const char *request_json, char **out_json, char **out_err);

/// Runs the full on-device game build pipeline (extract -> rewrite -> split & translate shaders ->
/// optional Mach-O framework synthesis).
/// `cancel_flag`: optional pointer to an atomic/volatile int32; set to non-zero to request cancellation.
int32_t nxbuilder_build_game(
    const char *request_json,
    nxbuilder_progress_cb progress_cb,
    const volatile int32_t *cancel_flag,
    void *user_ctx,
    char **out_json,
    char **out_err);

/// Synthesizes a standalone signed-ready ARM64 iOS Mach-O `DmGame<TitleID>.framework` from an existing
/// rewritten game directory (`*.patched.bin`, `*.fixups.tsv`, optional `nro.tsv`).
int32_t nxbuilder_synthesize_framework(const char *request_json, char **out_json, char **out_err);

/// Frees any string returned by `nxbuilder_*` in `out_json` or `out_err`.
void nxbuilder_free_string(char *ptr);

#ifdef __cplusplus
}
#endif

#endif // NXBUILDER_IOS_H
