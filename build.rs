fn main() {
    println!("cargo:rerun-if-changed=src/audio/eld_ffmpeg.c");
    println!("cargo:rerun-if-changed=src/linux/micsource.c");
    let libs = ["libavcodec", "libavutil", "libpipewire-0.3"];
    let probed: Vec<_> = libs
        .iter()
        .map(|name| pkg_config::Config::new().cargo_metadata(false).probe(name).unwrap())
        .collect();
    let mut build = cc::Build::new();
    build.file("src/audio/eld_ffmpeg.c").file("src/linux/micsource.c");
    for lib in &probed {
        for path in &lib.include_paths {
            build.include(path);
        }
    }
    build.compile("fleetpods_media");
    // Emit dynamic link flags after the static C archive so GNU ld --as-needed resolves them.
    for name in libs {
        pkg_config::Config::new().probe(name).unwrap();
    }
}
