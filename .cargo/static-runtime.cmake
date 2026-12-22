# Builds libopus with the C runtime in it, as config.toml has Rust link the
# Windows programs. Its build script has no setting for that.
set(OPUS_STATIC_RUNTIME ON CACHE BOOL "" FORCE)
