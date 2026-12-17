use std::{env, fs, path::PathBuf};

fn main() {
    println!("cargo:rerun-if-env-changed=SWARM_BUILD_MEDIA_PINS");
    println!("cargo:rerun-if-env-changed=SWARM_BUILD_FORWARD_ADOPTION_SOURCES");
    println!("cargo:rerun-if-changed=assets/qualified-forward-adoption-sources.json");
    let output = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo OUT_DIR"));
    let pins = match env::var_os("SWARM_BUILD_MEDIA_PINS") {
        Some(path) => {
            println!("cargo:rerun-if-changed={}", path.to_string_lossy());
            fs::read(path).expect("read release media pins")
        }
        None => b"{}".to_vec(),
    };
    fs::write(output.join("release-media.json"), pins).expect("write release media pins");
    let forward = match env::var_os("SWARM_BUILD_FORWARD_ADOPTION_SOURCES") {
        Some(path) => {
            println!("cargo:rerun-if-changed={}", path.to_string_lossy());
            fs::read(path).expect("read forward adoption sources")
        }
        None => fs::read("assets/qualified-forward-adoption-sources.json")
            .expect("read qualified forward adoption sources"),
    };
    fs::write(output.join("forward-adoption-sources.json"), forward)
        .expect("write forward adoption sources");
}
