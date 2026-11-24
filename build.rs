fn main() {
    println!("cargo:rerun-if-changed=assets/red.ico");

    if std::env::var_os("CARGO_CFG_WINDOWS").is_some() {
        winresource::WindowsResource::new()
            .set_icon("assets/red.ico")
            .compile()
            .expect("Nu s-a putut ingloba iconita in executabil");
    }
}