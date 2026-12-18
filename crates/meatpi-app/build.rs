fn main() {
    // The app's own palette (ui/theme.slint) is always dark, so pin the
    // built-in widgets (LineEdit, CheckBox, Button) to the dark variant too.
    // Otherwise they follow the system theme and render dark-on-dark labels
    // whenever the phone or browser is in light mode.
    let config = slint_build::CompilerConfiguration::new().with_style("fluent-dark".into());
    slint_build::compile_with_config("ui/app.slint", config).expect("failed to compile Slint UI");

    // The home's real addresses never go in the repo. Defaults for the
    // MeatHandler URL and the Home Assistant proxy port come from the
    // environment or the workspace's gitignored .env at build time; unset
    // means empty, and the user types the URL in the app.
    let env_file = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.env");
    println!("cargo:rerun-if-changed={}", env_file.display());
    let file = std::fs::read_to_string(&env_file).unwrap_or_default();
    for key in ["MEATHANDLER_URL", "MEATHANDLER_HA_PORT"] {
        println!("cargo:rerun-if-env-changed={key}");
        let from_file = file.lines().find_map(|line| {
            let (k, v) = line.trim().split_once('=')?;
            (k.trim() == key).then(|| v.trim().trim_matches('"').to_string())
        });
        let value = std::env::var(key).ok().or(from_file).unwrap_or_default();
        println!("cargo:rustc-env=MEATPI_BUILD_{key}={value}");
    }
}
