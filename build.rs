fn main() {
    // application icon (resource id 1 is what the window and taskbar use)
    #[cfg(windows)]
    {
        println!("cargo:rerun-if-changed=assets/dreamtube.rc");
        println!("cargo:rerun-if-changed=assets/dreamtube.ico");
        println!("cargo:rerun-if-changed=assets/accent");
        let _ = embed_resource::compile("assets/dreamtube.rc", embed_resource::NONE);
    }
}
