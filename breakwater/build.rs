fn main() {
    #[cfg(feature = "srt")]
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux") {
        let mut build = cc::Build::new();
        for (lib, version) in [
            ("libavfilter", "12.8"),
            ("libavcodec", "63"),
            ("libavformat", "63"),
            ("libavutil", "61"),
            ("srt", "1.5"),
            ("vulkan", "1.3"),
        ] {
            let library = pkg_config::Config::new()
                .atleast_version(version)
                .probe(lib)
                .unwrap_or_else(|e| panic!("the srt sink requires {lib} >= {version}: {e}"));
            build.includes(library.include_paths);
        }
        println!("cargo:rerun-if-changed=src/sinks/srt/media.c");
        build
            .file("src/sinks/srt/media.c")
            .compile("breakwater_media");
    }
}
