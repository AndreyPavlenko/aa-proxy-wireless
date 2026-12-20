// Based on aa-proxy-rs build.rs (Copyright (C) Mariusz Białończyk and aa-proxy-rs contributors), GPL-2.0-only.

fn main() {
    // protobuf-codegen emits no rerun-if-changed; without it any package file change reruns protoc.
    println!("cargo:rerun-if-changed=protos");
    protobuf_codegen::Codegen::new()
        .protoc()
        .protoc_path(&protoc_bin_vendored::protoc_bin_path().unwrap())
        .includes(["protos"])
        .input("protos/protos.proto")
        .input("protos/ev.proto")
        // Navigation channel messages: the core uses their ids, the app parses them
        .input("protos/nav_events.proto")
        .cargo_out_dir("protos")
        .run_from_script();
}
