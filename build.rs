fn main() {
    println!("cargo:rerun-if-changed=src/audio/eld_ffmpeg.c");
    println!("cargo:rerun-if-changed=src/linux/micsource.c");
    let codec = pkg_config::Config::new().cargo_metadata(false).probe("libavcodec").unwrap();
    let util = pkg_config::Config::new().cargo_metadata(false).probe("libavutil").unwrap();
    let pipewire =
        pkg_config::Config::new().cargo_metadata(false).probe("libpipewire-0.3").unwrap();
    let mut build = cc::Build::new();
    build.file("src/audio/eld_ffmpeg.c").file("src/linux/micsource.c");
    for path in codec.include_paths.iter().chain(&util.include_paths).chain(&pipewire.include_paths)
    {
        build.include(path);
    }
    build.compile("fleetpods_media");
    // The static C archive references these libraries, so emit them after it.
    for lib in [&codec, &util, &pipewire] {
        for path in &lib.link_paths {
            println!("cargo:rustc-link-search=native={}", path.display());
        }
        for name in &lib.libs {
            println!("cargo:rustc-link-lib={name}");
        }
    }
}
