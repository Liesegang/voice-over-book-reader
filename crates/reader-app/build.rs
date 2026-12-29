fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        println!("cargo:rerun-if-changed=src/open_documents.m");
        cc::Build::new()
            .file("src/open_documents.m")
            .flag("-fobjc-arc")
            .compile("reader_open_documents");
    }
}
