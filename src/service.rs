use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use crate::util::{Error, Paths, executable_in_dir, find_executable_on_path, make_absolute};

#[derive(Debug, Default)]
pub struct ServiceInstallOptions {
    pub dry_run: bool,
    pub no_enable: bool,
}

#[derive(Debug, Default)]
pub struct ServiceUninstallOptions {
    pub no_enable: bool,
}

pub fn is_installed(paths: &Paths) -> bool {
    #[cfg(target_os = "linux")]
    {
        let Some(dir) = systemd_user_dir(paths) else {
            return false;
        };
        dir.join("cargo-janitor.service").is_file() && dir.join("cargo-janitor.timer").is_file()
    }

    #[cfg(target_os = "macos")]
    {
        let Some(plist) = launchd_plist_path(paths) else {
            return false;
        };
        plist.is_file()
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = paths;
        false
    }
}

pub fn cmd_install(paths: &Paths, opts: ServiceInstallOptions) -> Result<(), Error> {
    let exe = current_exe_abs()?;
    let cargo_home_abs = env::var_os("CARGO_HOME")
        .filter(|v| !v.is_empty())
        .map(|v| make_absolute(Path::new(&v)));
    let cargo_bin_abs = resolve_cargo_abs(paths);

    #[cfg(target_os = "linux")]
    {
        let dir = systemd_user_dir(paths).ok_or_else(|| {
            Error::runtime("could not determine systemd user dir (XDG_CONFIG_HOME and HOME unset)")
        })?;
        let svc_path = dir.join("cargo-janitor.service");
        let tmr_path = dir.join("cargo-janitor.timer");
        let svc_text =
            render_systemd_service(&exe, cargo_home_abs.as_deref(), cargo_bin_abs.as_deref());
        let tmr_text = render_systemd_timer();

        if opts.dry_run {
            println!("# {}", svc_path.display());
            print!("{svc_text}");
            println!("\n# {}", tmr_path.display());
            print!("{tmr_text}");
            return Ok(());
        }

        fs::create_dir_all(&dir)
            .map_err(|e| Error::io(format!("creating {}", dir.display()), e))?;
        fs::write(&svc_path, &svc_text)
            .map_err(|e| Error::io(format!("writing {}", svc_path.display()), e))?;
        fs::write(&tmr_path, tmr_text)
            .map_err(|e| Error::io(format!("writing {}", tmr_path.display()), e))?;
        println!("wrote {}", svc_path.display());
        println!("wrote {}", tmr_path.display());

        if !opts.no_enable {
            run_tool("systemctl", &["--user", "daemon-reload"])?;
            run_tool(
                "systemctl",
                &["--user", "enable", "--now", "cargo-janitor.timer"],
            )?;
            println!("enabled cargo-janitor.timer");
        }
        Ok(())
    }

    #[cfg(target_os = "macos")]
    {
        let plist_path = launchd_plist_path(paths)
            .ok_or_else(|| Error::runtime("could not determine LaunchAgents dir (HOME unset)"))?;
        let plist_text =
            render_launchd_plist(&exe, cargo_home_abs.as_deref(), cargo_bin_abs.as_deref());

        if opts.dry_run {
            println!("<!-- {} -->", plist_path.display());
            print!("{plist_text}");
            return Ok(());
        }

        if let Some(parent) = plist_path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| Error::io(format!("creating {}", parent.display()), e))?;
        }
        fs::write(&plist_path, &plist_text)
            .map_err(|e| Error::io(format!("writing {}", plist_path.display()), e))?;
        println!("wrote {}", plist_path.display());

        if !opts.no_enable {
            let plist_str = plist_path.to_string_lossy();
            run_tool("launchctl", &["load", "-w", &plist_str])?;
            println!("loaded dev.cargo-janitor");
        }
        Ok(())
    }

    #[cfg(target_os = "windows")]
    {
        let _ = (paths, opts, cargo_bin_abs);
        println!(
            "Automatic service installation is not supported on Windows. Run this command to create a scheduled task:"
        );
        println!("  {}", render_schtasks_create(&exe));
        if let Some(ch) = cargo_home_abs {
            println!(
                "Note: ensure CARGO_HOME={} is set in your user environment.",
                ch.display()
            );
        }
        Ok(())
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        let _ = (paths, opts, cargo_home_abs, cargo_bin_abs);
        println!("Automatic service installation is not supported on this OS.");
        println!("Add a cron job instead:");
        println!("  */15 * * * * {} run", exe.display());
        Ok(())
    }
}

pub fn cmd_uninstall(paths: &Paths, opts: ServiceUninstallOptions) -> Result<(), Error> {
    #[cfg(target_os = "linux")]
    {
        let dir = systemd_user_dir(paths).ok_or_else(|| {
            Error::runtime("could not determine systemd user dir (XDG_CONFIG_HOME and HOME unset)")
        })?;
        let svc_path = dir.join("cargo-janitor.service");
        let tmr_path = dir.join("cargo-janitor.timer");

        if !opts.no_enable {
            let _ = run_tool(
                "systemctl",
                &["--user", "disable", "--now", "cargo-janitor.timer"],
            );
        }

        remove_if_exists(&tmr_path)?;
        remove_if_exists(&svc_path)?;

        if !opts.no_enable {
            let _ = run_tool("systemctl", &["--user", "daemon-reload"]);
        }
        println!("uninstalled systemd user units");
        Ok(())
    }

    #[cfg(target_os = "macos")]
    {
        let plist_path = launchd_plist_path(paths)
            .ok_or_else(|| Error::runtime("could not determine LaunchAgents dir (HOME unset)"))?;
        if !opts.no_enable && plist_path.exists() {
            let plist_str = plist_path.to_string_lossy();
            let _ = run_tool("launchctl", &["unload", "-w", &plist_str]);
        }
        remove_if_exists(&plist_path)?;
        println!("uninstalled launchd agent");
        Ok(())
    }

    #[cfg(target_os = "windows")]
    {
        let _ = (paths, opts);
        println!("Remove the scheduled task manually with:");
        println!("  schtasks /Delete /TN \"cargo-janitor\" /F");
        Ok(())
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        let _ = (paths, opts);
        println!("Remove the cargo-janitor entry from your crontab.");
        Ok(())
    }
}

fn current_exe_abs() -> Result<PathBuf, Error> {
    let exe = env::current_exe().map_err(|e| Error::io("resolving current executable", e))?;
    Ok(fs::canonicalize(&exe).unwrap_or(exe))
}

/// Resolve `cargo` to an absolute path: env `CARGO`, else search `PATH`, else `$CARGO_HOME/bin/cargo`.
fn resolve_cargo_abs(paths: &Paths) -> Option<PathBuf> {
    if let Some(cargo_env) = env::var_os("CARGO").filter(|v| !v.is_empty()) {
        let p = PathBuf::from(&cargo_env);
        if p.components().count() > 1 || p.is_absolute() {
            return Some(make_absolute(&p));
        }
        if let Some(found) = find_executable_on_path(&cargo_env.to_string_lossy()) {
            return Some(make_absolute(&found));
        }
        return Some(make_absolute(&p));
    }

    if let Some(found) = find_executable_on_path("cargo") {
        return Some(make_absolute(&found));
    }

    let cargo_home_bin = paths.cargo_home.join("bin");
    if let Some(found) = executable_in_dir(&cargo_home_bin, "cargo") {
        return Some(make_absolute(&found));
    }

    None
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn remove_if_exists(path: &Path) -> Result<(), Error> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(Error::io(format!("removing {}", path.display()), e)),
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn run_tool(program: &str, args: &[&str]) -> Result<(), Error> {
    let output = std::process::Command::new(program)
        .args(args)
        .output()
        .map_err(|e| Error::io(format!("running {program}"), e))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(Error::runtime(format!(
            "{program} {} failed: {}",
            args.join(" "),
            stderr.trim()
        )));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn systemd_user_dir(paths: &Paths) -> Option<PathBuf> {
    let base = env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| paths.home.as_ref().map(|h| h.join(".config")))?;
    Some(base.join("systemd").join("user"))
}

#[cfg(target_os = "macos")]
fn launchd_plist_path(paths: &Paths) -> Option<PathBuf> {
    Some(
        paths
            .home
            .as_ref()?
            .join("Library")
            .join("LaunchAgents")
            .join("dev.cargo-janitor.plist"),
    )
}

#[cfg(any(target_os = "linux", test))]
fn escape_systemd_value(s: &str) -> String {
    s.replace('%', "%%")
}

#[cfg(any(target_os = "linux", test))]
fn format_systemd_env_line(key: &str, val: &Path) -> String {
    let escaped = escape_systemd_value(&val.to_string_lossy());
    if escaped.contains(char::is_whitespace) || escaped.contains('"') || escaped.contains('\\') {
        format!(
            "Environment=\"{key}={}\"\n",
            escaped.replace('\\', "\\\\").replace('"', "\\\"")
        )
    } else {
        format!("Environment={key}={escaped}\n")
    }
}

#[cfg(any(target_os = "linux", test))]
fn render_systemd_service(
    exe: &Path,
    cargo_home: Option<&Path>,
    cargo_bin: Option<&Path>,
) -> String {
    let exe_escaped = escape_systemd_value(&exe.to_string_lossy());
    let exec_start = if exe_escaped.contains(char::is_whitespace) || exe_escaped.contains('"') {
        format!(
            "\"{}\" run",
            exe_escaped.replace('\\', "\\\\").replace('"', "\\\"")
        )
    } else {
        format!("{exe_escaped} run")
    };

    let mut out = String::new();
    out.push_str("[Unit]\n");
    out.push_str("Description=cargo-janitor build cache cleanup\n\n");
    out.push_str("[Service]\n");
    out.push_str("Type=oneshot\n");
    out.push_str(&format!("ExecStart={exec_start}\n"));
    out.push_str("Nice=10\n");
    out.push_str("IOSchedulingClass=idle\n");
    if let Some(ch) = cargo_home {
        out.push_str(&format_systemd_env_line("CARGO_HOME", ch));
    }
    if let Some(cargo) = cargo_bin {
        out.push_str(&format_systemd_env_line("CARGO", cargo));
    }
    out
}

#[cfg(any(target_os = "linux", test))]
fn render_systemd_timer() -> &'static str {
    "\
[Unit]
Description=Run cargo-janitor periodically

[Timer]
OnBootSec=5min
OnUnitActiveSec=15min
Persistent=true

[Install]
WantedBy=timers.target
"
}

#[cfg(any(target_os = "macos", test))]
fn render_launchd_plist(exe: &Path, cargo_home: Option<&Path>, cargo_bin: Option<&Path>) -> String {
    let exe_xml = xml_escape(&exe.to_string_lossy());
    let mut env_block = String::new();
    if cargo_home.is_some() || cargo_bin.is_some() {
        env_block.push_str("    <key>EnvironmentVariables</key>\n");
        env_block.push_str("    <dict>\n");
        if let Some(ch) = cargo_home {
            env_block.push_str("        <key>CARGO_HOME</key>\n");
            env_block.push_str(&format!(
                "        <string>{}</string>\n",
                xml_escape(&ch.to_string_lossy())
            ));
        }
        if let Some(cargo) = cargo_bin {
            env_block.push_str("        <key>CARGO</key>\n");
            env_block.push_str(&format!(
                "        <string>{}</string>\n",
                xml_escape(&cargo.to_string_lossy())
            ));
        }
        env_block.push_str("    </dict>\n");
    }

    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
<plist version=\"1.0\">\n\
<dict>\n\
    <key>Label</key>\n\
    <string>dev.cargo-janitor</string>\n\
    <key>ProgramArguments</key>\n\
    <array>\n\
        <string>{exe_xml}</string>\n\
        <string>run</string>\n\
    </array>\n\
    <key>StartInterval</key>\n\
    <integer>900</integer>\n\
{env_block}\
</dict>\n\
</plist>\n"
    )
}

#[cfg(any(target_os = "macos", test))]
fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c => out.push(c),
        }
    }
    out
}

#[cfg(any(target_os = "windows", test))]
fn render_schtasks_create(exe: &Path) -> String {
    format!(
        "schtasks /Create /SC MINUTE /MO 15 /TN \"cargo-janitor\" /TR \"\\\"{}\\\" run\" /F",
        exe.display()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn systemd_unit_rendering_and_percent_escaping() {
        let svc = render_systemd_service(
            Path::new("/opt/100%/cargo-janitor"),
            Some(Path::new("/home/u%1/.cargo")),
            Some(Path::new("/home/u%1/.cargo/bin/cargo")),
        );
        assert!(svc.contains("Type=oneshot"));
        assert!(svc.contains("ExecStart=/opt/100%%/cargo-janitor run"));
        assert!(svc.contains("Nice=10"));
        assert!(svc.contains("IOSchedulingClass=idle"));
        assert!(svc.contains("Environment=CARGO_HOME=/home/u%%1/.cargo"));
        assert!(svc.contains("Environment=CARGO=/home/u%%1/.cargo/bin/cargo"));

        let tmr = render_systemd_timer();
        assert!(tmr.contains("OnBootSec=5min"));
        assert!(tmr.contains("OnUnitActiveSec=15min"));
        assert!(tmr.contains("Persistent=true"));
        assert!(tmr.contains("WantedBy=timers.target"));
    }

    #[test]
    fn launchd_plist_rendering() {
        let plist = render_launchd_plist(
            Path::new("/Users/a/bin/cargo-janitor"),
            Some(Path::new("/Users/a/.cargo&test")),
            Some(Path::new("/Users/a/.cargo/bin/cargo")),
        );
        assert!(plist.contains("<string>dev.cargo-janitor</string>"));
        assert!(plist.contains("<integer>900</integer>"));
        assert!(plist.contains("<string>/Users/a/bin/cargo-janitor</string>"));
        assert!(plist.contains("<string>run</string>"));
        assert!(plist.contains("<key>EnvironmentVariables</key>"));
        assert!(plist.contains("<string>/Users/a/.cargo&amp;test</string>"));
        assert!(plist.contains("<key>CARGO</key>"));
        assert!(plist.contains("<string>/Users/a/.cargo/bin/cargo</string>"));
    }

    #[test]
    fn windows_schtasks_hint() {
        let hint = render_schtasks_create(Path::new(r"C:\Users\a\.cargo\bin\cargo-janitor.exe"));
        assert!(hint.contains("schtasks /Create /SC MINUTE /MO 15"));
        assert!(hint.contains("cargo-janitor.exe"));
    }
}
