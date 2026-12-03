use std::env;

fn main() {
    println!("cargo:rustc-check-cfg=cfg(proxy_dev_profile)");
    if env::var("PROFILE").as_deref() == Ok("debug") {
        println!("cargo:rustc-cfg=proxy_dev_profile");
    }

    if let Ok(eql_version) = env::var("CS_EQL_VERSION") {
        println!(
            "cargo:rustc-env=EQL_VERSION_AT_BUILD_TIME={}",
            eql_version.trim()
        );
    }
}
