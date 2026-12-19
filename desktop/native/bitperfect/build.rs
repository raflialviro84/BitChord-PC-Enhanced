fn main() {
    // napi-sys resolves Node-API symbols from the host process at runtime on
    // Windows (libloading), so no import library or delay-load hook is needed.
    #[cfg(not(windows))]
    napi_build::setup();
}
