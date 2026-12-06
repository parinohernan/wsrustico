fn main() {
    println!("cargo:rerun-if-changed=src/ui/window.slint");
    slint_build::compile("src/ui/window.slint").expect("compile Slint UI");
}
