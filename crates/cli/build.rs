#[path = "../build_version.rs"]
mod build_version;

fn main() {
    build_version::emit();
}
