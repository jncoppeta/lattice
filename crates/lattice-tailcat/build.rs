use std::env;
use std::path::PathBuf;
use std::process::Command;

const SLIM_BUILD_TAGS: &str = "ts_omit_ace,ts_omit_acme,ts_omit_advertiseexitnode,ts_omit_advertiseroutes,ts_omit_appconnectors,ts_omit_aws,ts_omit_bird,ts_omit_cachenetmap,ts_omit_captiveportal,ts_omit_capture,ts_omit_cliconndiag,ts_omit_clientmetrics,ts_omit_clientupdate,ts_omit_cloud,ts_omit_colorable,ts_omit_completion,ts_omit_completion_scripts,ts_omit_conn25,ts_omit_connreject,ts_omit_debug,ts_omit_debugeventbus,ts_omit_debugportmapper,ts_omit_desktop_sessions,ts_omit_dns,ts_omit_dnsresolvecache,ts_omit_doctor,ts_omit_drive,ts_omit_exitnodehealth,ts_omit_favorites,ts_omit_flashappliance,ts_omit_health,ts_omit_hujsonconf,ts_omit_identityfederation,ts_omit_ipnbus,ts_omit_iptables,ts_omit_kube,ts_omit_linkspeed,ts_omit_linuxdnsfight,ts_omit_listenrawdisco,ts_omit_logtail,ts_omit_netlog,ts_omit_networkmanager,ts_omit_oauthkey,ts_omit_osrouter,ts_omit_outboundproxy,ts_omit_peerapiclient,ts_omit_peerapiserver,ts_omit_portlist,ts_omit_portmapper,ts_omit_posture,ts_omit_relayserver,ts_omit_remoteconfig,ts_omit_resolved,ts_omit_routecheck,ts_omit_runtimemetrics,ts_omit_sdnotify,ts_omit_serve,ts_omit_serviceclientprefs,ts_omit_synology,ts_omit_syslog,ts_omit_syspolicy,ts_omit_systray,ts_omit_taildrop,ts_omit_tailnetlock,ts_omit_tap,ts_omit_tpm,ts_omit_tundevstats,ts_omit_unixsocketidentity,ts_omit_useexitnode,ts_omit_usermetrics,ts_omit_useroutes,ts_omit_wakeonlan,ts_omit_webbrowser,ts_omit_webclient";

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let bridge_dir = manifest_dir.join("go-bridge");
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let archive = out_dir.join("liblattice_tailcat.a");

    println!("cargo:rerun-if-changed=go-bridge/main.go");
    println!("cargo:rerun-if-changed=go-bridge/go.mod");
    println!("cargo:rerun-if-changed=go-bridge/go.sum");
    println!("cargo:rerun-if-changed=go-bridge/third_party");

    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_else(|_| env::consts::OS.to_string());
    let target_arch =
        env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_else(|_| env::consts::ARCH.to_string());
    let goos = match target_os.as_str() {
        "macos" => "darwin",
        "linux" => "linux",
        other => other,
    };
    let goarch = match target_arch.as_str() {
        "aarch64" => "arm64",
        "x86_64" => "amd64",
        "x86" => "386",
        "arm" => "arm",
        other => other,
    };

    let mut cmd = Command::new("go");
    cmd.current_dir(&bridge_dir)
        .env("CGO_ENABLED", "1")
        .env("GOOS", goos)
        .env("GOARCH", goarch)
        .env("GOPROXY", "https://proxy.golang.org,direct");

    if target_os == "windows" && env::consts::OS != "windows" {
        if env::var("CC").is_err() {
            cmd.env("CC", "x86_64-w64-mingw32-gcc");
        }
    }

    if target_os == "macos" {
        let apple_arch = match target_arch.as_str() {
            "aarch64" => Some("arm64"),
            "x86_64" => Some("x86_64"),
            _ => None,
        };
        if let Some(arch) = apple_arch {
            let append_arch = |var: &str| -> String {
                let flag = format!("-arch {arch}");
                match env::var(var) {
                    Ok(existing) if !existing.trim().is_empty() => {
                        if existing.contains(&flag) {
                            existing
                        } else {
                            format!("{existing} {flag}")
                        }
                    }
                    _ => flag,
                }
            };
            cmd.env("CGO_CFLAGS", append_arch("CGO_CFLAGS"));
            cmd.env("CGO_LDFLAGS", append_arch("CGO_LDFLAGS"));
        }
    }

    cmd.args([
        "build",
        "-buildmode=c-archive",
        "-tags",
        SLIM_BUILD_TAGS,
        "-o",
        archive.to_str().expect("valid OUT_DIR path"),
        ".",
    ]);

    let status = cmd
        .status()
        .expect("failed to invoke `go` to build native embedded liblattice_tailcat.a");
    if !status.success() {
        panic!("go build -buildmode=c-archive for lattice-tailcat failed with {status}");
    }

    println!("cargo:rustc-link-search=native={}", out_dir.display());
    println!("cargo:rustc-link-lib=static=lattice_tailcat");

    match target_os.as_str() {
        "linux" => {
            println!("cargo:rustc-link-lib=dylib=pthread");
            println!("cargo:rustc-link-lib=dylib=dl");
            println!("cargo:rustc-link-lib=dylib=m");
            println!("cargo:rustc-link-lib=dylib=resolv");
        }
        "macos" => {
            println!("cargo:rustc-link-lib=framework=CoreFoundation");
            println!("cargo:rustc-link-lib=framework=Security");
            println!("cargo:rustc-link-lib=framework=SystemConfiguration");
            println!("cargo:rustc-link-lib=dylib=resolv");
        }
        "windows" => {
            for lib in [
                "ws2_32",
                "iphlpapi",
                "ntdll",
                "userenv",
                "winmm",
                "crypt32",
                "secur32",
                "bcrypt",
                "ole32",
                "advapi32",
                "dnsapi",
                "shell32",
                "rpcrt4",
            ] {
                println!("cargo:rustc-link-lib=dylib={lib}");
            }
        }
        _ => {}
    }
}
