//! Links the system's shared libopus for the `opus-system` feature, found
//! through pkg-config (`opus.pc`). Without that feature it does nothing.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    #[cfg(feature = "opus-system")]
    if let Err(e) = pkg_config::Config::new().probe("opus") {
        panic!(
            "feature opus-system needs the libopus development files (Debian and Ubuntu: \
             libopus-dev, Fedora: opus-devel, Arch: opus), or build with feature opus \
             instead: {e}"
        );
    }
}
