//! Features of this build, for programs that run nvoc.
//!
//! A feature means the build has the option, not that the GPU supports it.

use crate::constants::app;
use crate::json;

const SCHEMA: u32 = 1;

const FEATURES: &[&str] = &[
    "apply.json",
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    "curve.edit",
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    "curve.read",
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    "experimental.json",
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    "experimental.offsets",
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    "info.experimental_ranges",
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    "info.gpu_clock_lock",
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    "info.msvdd_ranges",
    "info.offset_ranges",
    "reset.json",
];

pub fn render(as_json: bool) -> String {
    if as_json {
        let features: Vec<String> = FEATURES.iter().map(|f| json::quoted(f)).collect();
        format!(
            "{{\"schema\":{SCHEMA},\"version\":{},\"features\":[{}]}}",
            json::quoted(app::VERSION),
            features.join(",")
        )
    } else {
        format!(
            "version: {}\nfeatures: {}",
            app::VERSION,
            FEATURES.join(", ")
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_has_schema_version_and_features() {
        let doc: serde_json::Value = serde_json::from_str(&render(true)).unwrap();
        assert_eq!(
            doc,
            serde_json::json!({"schema": 1, "version": app::VERSION, "features": FEATURES})
        );
    }

    #[test]
    fn human_output_has_version_and_features() {
        assert_eq!(
            render(false),
            format!(
                "version: {}\nfeatures: {}",
                app::VERSION,
                FEATURES.join(", ")
            )
        );
    }

    #[test]
    fn features_listed_only_on_linux_x86_64() {
        for feature in [
            "curve.edit",
            "curve.read",
            "experimental.json",
            "experimental.offsets",
            "info.experimental_ranges",
            "info.gpu_clock_lock",
            "info.msvdd_ranges",
        ] {
            assert_eq!(
                FEATURES.contains(&feature),
                cfg!(all(target_os = "linux", target_arch = "x86_64")),
                "{feature}"
            );
        }
    }

    #[test]
    fn json_features_listed() {
        for feature in ["apply.json", "info.offset_ranges", "reset.json"] {
            assert!(FEATURES.contains(&feature), "{feature}");
        }
    }

    // A child process, so that no other test can have loaded NVML.
    #[test]
    #[cfg(target_os = "linux")]
    fn runs_without_loading_nvml() {
        const CHILD: &str = "NVOC_CAPABILITIES_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let config =
                crate::cli::Config::try_from_iter(["nvoc", "capabilities", "--json"]).unwrap();
            let result = crate::run_config(config, |_, _, _| unreachable!());
            assert!(result.is_ok(), "{}", result.unwrap_err());
            let maps = std::fs::read_to_string("/proc/self/maps").unwrap();
            assert!(!maps.contains("libnvidia-ml"), "NVML was loaded");
            return;
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "capabilities::tests::runs_without_loading_nvml",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains(&render(true)),
            "{stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
