use cfg_aliases::cfg_aliases;

fn main() {
    // Setup cfg aliases
    cfg_aliases! {
        // Convenience aliases
        wasm_browser: { all(target_family = "wasm", target_os = "unknown") },
        // Platforms where the `mtu` crate can report an interface MTU
        interface_mtu: { not(any(all(target_family = "wasm", target_os = "unknown"), target_os = "illumos")) },
    }
}
