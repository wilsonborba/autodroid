use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use tempfile::TempDir;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn scripts_dir() -> PathBuf {
    repo_root().join("scripts")
}

fn write_executable(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent directory");
    }
    fs::write(path, content).expect("write executable script");
    let mut perms = fs::metadata(path).expect("stat file").permissions();
    perms.set_mode(0o755);
    fs::set_permissions(path, perms).expect("chmod +x");
}

fn write_fake_usable_adb(path: &Path, include_pair: bool) {
    let pair_line = if include_pair {
        "  pair HOST[:PORT] [PAIRING_CODE]  pair with a device for secure TCP/IP"
    } else {
        "  connect HOST[:PORT]  connect to a device via TCP/IP"
    };
    let script = format!(
        "#!/usr/bin/env bash\n\
         case \"${{1:-}}\" in\n\
           version)\n\
             echo 'Android Debug Bridge version 1.0.41'\n\
             echo 'Version 35.0.2-12147458'\n\
             ;;\n\
           --help|help)\n\
             echo 'Android Debug Bridge'\n\
             echo '{pair_line}'\n\
             ;;\n\
           *)\n\
             echo 'fake adb ok'\n\
             ;;\n\
         esac\n"
    );
    write_executable(path, &script);
}

fn write_fake_broken_adb(path: &Path) {
    write_executable(
        path,
        "#!/usr/bin/env bash\necho 'Exec format error' >&2\nexit 126\n",
    );
}

fn run_bash(script: &Path, args: &[&str], envs: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new("bash");
    cmd.arg(script).args(args);
    cmd.env_clear();
    for (k, v) in envs {
        cmd.env(k, v);
    }
    cmd.output().expect("execute bash script")
}

fn combined_output(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

#[test]
fn all_scripts_pass_bash_syntax_check_and_are_executable() {
    let mut count = 0usize;
    let dir = scripts_dir();
    let mut entries: Vec<PathBuf> = fs::read_dir(&dir)
        .expect("read scripts directory")
        .filter_map(|e| e.ok().map(|entry| entry.path()))
        .filter(|p| p.extension().and_then(|ext| ext.to_str()) == Some("sh"))
        .collect();
    entries.sort();

    assert!(
        entries.len() >= 8,
        "expected at least 8 shell scripts in scripts/, found {}",
        entries.len()
    );

    for script in entries {
        let mode = fs::metadata(&script)
            .expect("stat script")
            .permissions()
            .mode();
        assert_ne!(
            mode & 0o111,
            0,
            "script must be executable: {}",
            script.display()
        );

        let output = Command::new("bash")
            .arg("-n")
            .arg(&script)
            .output()
            .expect("run bash -n");
        assert!(
            output.status.success(),
            "bash -n failed for {}: {}",
            script.display(),
            combined_output(&output)
        );
        count += 1;
    }

    assert!(count >= 8);
}

#[test]
fn install_reuses_existing_usable_adb_and_writes_non_secret_config() {
    let temp = TempDir::new().expect("temp dir");
    let fake_bin = temp.path().join("system-bin");
    let fake_adb = fake_bin.join("adb");
    write_fake_usable_adb(&fake_adb, true);

    let install_dir = temp.path().join("install");
    let config_dir = temp.path().join("config");
    let fake_home = temp.path().join("home");
    fs::create_dir_all(&fake_home).expect("create fake home");

    let path_env = format!("{}:/usr/bin:/bin", fake_bin.display());
    let output = run_bash(
        &scripts_dir().join("install.sh"),
        &[
            "--non-interactive",
            "--adb-mode",
            "auto",
            "--install-dir",
            install_dir.to_str().expect("utf8 path"),
            "--config-dir",
            config_dir.to_str().expect("utf8 path"),
            "--cloud-mode",
            "standalone",
            "--skip-udev",
        ],
        &[
            ("PATH", &path_env),
            ("HOME", fake_home.to_str().expect("utf8 home")),
        ],
    );

    assert!(
        output.status.success(),
        "install.sh failed: {}",
        combined_output(&output)
    );

    let conf_path = config_dir.join("engine.conf");
    let conf = fs::read_to_string(&conf_path).expect("read engine.conf");
    assert!(install_dir.join("avd").is_dir());
    assert!(conf.contains(&format!("avd_home={}", install_dir.join("avd").display())));
    assert!(conf.contains(&format!("adb_path={}", fake_adb.display())));
    assert!(conf.contains("adb_managed=false"));
    assert!(conf.contains("adb_wifi_pairing=true"));
    assert!(conf.contains("cloud_mode=standalone"));
    assert!(conf.contains("cloud_base_url=https://api.asodya.com/apps/autodroid/v1"));
    assert!(!conf.contains("DB_PASSWORD="));
    assert!(!conf.contains("AUTODROID_CLOUD_ENROLLMENT_TOKEN="));

    let env_path = install_dir.join(".env");
    let env_mode = fs::metadata(&env_path)
        .expect("stat .env")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(env_mode, 0o600, ".env must have mode 0600");
    let env_content = fs::read_to_string(&env_path).expect("read .env");
    assert!(env_content.contains("HOST=0.0.0.0"));
    assert!(env_content.contains("PORT=7777"));
}

#[test]
fn install_missing_or_broken_adb_triggers_managed_dry_run_plan() {
    let temp = TempDir::new().expect("temp dir");
    let fake_bin = temp.path().join("broken-bin");
    let broken_adb = fake_bin.join("adb");
    write_fake_broken_adb(&broken_adb);

    let install_dir = temp.path().join("install");
    let config_dir = temp.path().join("config");
    let fake_home = temp.path().join("home");
    fs::create_dir_all(&fake_home).expect("create fake home");

    let path_env = format!("{}:/usr/bin:/bin", fake_bin.display());
    let output = run_bash(
        &scripts_dir().join("install.sh"),
        &[
            "--non-interactive",
            "--dry-run",
            "--adb-mode",
            "auto",
            "--install-dir",
            install_dir.to_str().expect("utf8 path"),
            "--config-dir",
            config_dir.to_str().expect("utf8 path"),
        ],
        &[
            ("PATH", &path_env),
            ("HOME", fake_home.to_str().expect("utf8 home")),
        ],
    );

    let text = combined_output(&output);
    assert!(output.status.success(), "install.sh dry-run failed: {text}");
    assert!(
        text.contains("Existing ADB is unusable"),
        "expected unusable ADB warning: {text}"
    );
    assert!(
        text.contains("adb_managed=true") || text.contains("dry-run-freebsd-pkg"),
        "expected managed install plan: {text}"
    );
    assert!(
        !config_dir.join("engine.conf").exists(),
        "--dry-run must not write engine.conf"
    );

    // Explicit --adb-mode reuse must fail when only a broken ADB exists.
    let reuse_fail = run_bash(
        &scripts_dir().join("install.sh"),
        &[
            "--non-interactive",
            "--dry-run",
            "--adb-mode",
            "reuse",
            "--install-dir",
            install_dir.to_str().expect("utf8 path"),
            "--config-dir",
            config_dir.to_str().expect("utf8 path"),
        ],
        &[
            ("PATH", &path_env),
            ("HOME", fake_home.to_str().expect("utf8 home")),
        ],
    );
    assert!(
        !reuse_fail.status.success(),
        "--adb-mode reuse must fail when ADB is unusable"
    );
}

#[test]
fn uninstall_preserves_reused_system_adb_and_keeps_data_by_default() {
    let temp = TempDir::new().expect("temp dir");
    let system_bin = temp.path().join("system-bin");
    let system_adb = system_bin.join("adb");
    write_fake_usable_adb(&system_adb, true);

    let install_dir = temp.path().join("install");
    let config_dir = temp.path().join("config");
    let fake_home = temp.path().join("home");
    fs::create_dir_all(&fake_home).expect("create fake home");

    let path_env = format!("{}:/usr/bin:/bin", system_bin.display());
    let install_out = run_bash(
        &scripts_dir().join("install.sh"),
        &[
            "--non-interactive",
            "--install-dir",
            install_dir.to_str().expect("utf8 path"),
            "--config-dir",
            config_dir.to_str().expect("utf8 path"),
            "--skip-udev",
        ],
        &[
            ("PATH", &path_env),
            ("HOME", fake_home.to_str().expect("utf8 home")),
        ],
    );
    assert!(
        install_out.status.success(),
        "install failed: {}",
        combined_output(&install_out)
    );

    let sentinel_db = install_dir.join("var").join("autodroid_engine.db");
    fs::write(&sentinel_db, "keep-me").expect("write sentinel db");

    let uninstall_out = run_bash(
        &scripts_dir().join("uninstall.sh"),
        &[
            "--yes",
            "--config-dir",
            config_dir.to_str().expect("utf8 path"),
        ],
        &[
            ("PATH", "/usr/bin:/bin"),
            ("HOME", fake_home.to_str().expect("utf8 home")),
        ],
    );
    let text = combined_output(&uninstall_out);
    assert!(uninstall_out.status.success(), "uninstall failed: {text}");
    assert!(
        system_adb.exists(),
        "reused system ADB must NEVER be deleted by uninstall.sh"
    );
    assert!(
        sentinel_db.exists(),
        "user data must be preserved when --purge-data is omitted"
    );
    assert!(
        install_dir.join(".env").exists(),
        ".env must be preserved when --purge-data is omitted"
    );
    assert!(
        !config_dir.join("engine.conf").exists(),
        "engine.conf should be removed on uninstall"
    );
    assert!(text.contains("Preserving reused system ADB"));
}

#[test]
fn uninstall_removes_managed_adb_and_purges_data_with_flag() {
    let temp = TempDir::new().expect("temp dir");
    let install_dir = temp.path().join("install");
    let config_dir = temp.path().join("config");
    let fake_home = temp.path().join("home");
    let managed_adb = install_dir.join("bin").join("platform-tools").join("adb");
    write_fake_usable_adb(&managed_adb, true);
    fs::create_dir_all(install_dir.join("var")).expect("create var dir");
    fs::create_dir_all(&config_dir).expect("create config dir");
    fs::create_dir_all(&fake_home).expect("create fake home");

    let env_file = install_dir.join(".env");
    fs::write(&env_file, "AUTODROID_ENV=production\n").expect("write .env");
    fs::write(install_dir.join("var").join("data.db"), "delete-me").expect("write data");
    fs::write(
        config_dir.join("engine.conf"),
        format!(
            "install_dir={}\nconfig_dir={}\nenv_file={}\nadb_path={}\nadb_managed=true\n",
            install_dir.display(),
            config_dir.display(),
            env_file.display(),
            managed_adb.display()
        ),
    )
    .expect("write engine.conf");

    let output = run_bash(
        &scripts_dir().join("uninstall.sh"),
        &[
            "--yes",
            "--purge-data",
            "--config-dir",
            config_dir.to_str().expect("utf8 path"),
        ],
        &[
            ("PATH", "/usr/bin:/bin"),
            ("HOME", fake_home.to_str().expect("utf8 home")),
        ],
    );
    assert!(
        output.status.success(),
        "uninstall failed: {}",
        combined_output(&output)
    );
    assert!(!managed_adb.exists(), "managed ADB must be removed");
    assert!(!env_file.exists(), ".env must be removed with --purge-data");
    assert!(
        !install_dir.join("var").exists(),
        "var/ must be removed with --purge-data"
    );
}

#[test]
fn uninstall_refuses_to_delete_external_adb_even_if_marked_managed() {
    let temp = TempDir::new().expect("temp dir");
    let install_dir = temp.path().join("install");
    let config_dir = temp.path().join("config");
    let external_adb = temp.path().join("external").join("adb");
    write_fake_usable_adb(&external_adb, true);
    fs::create_dir_all(&install_dir).expect("create install dir");
    fs::create_dir_all(&config_dir).expect("create config dir");

    fs::write(
        config_dir.join("engine.conf"),
        format!(
            "install_dir={}\nadb_path={}\nadb_managed=true\n",
            install_dir.display(),
            external_adb.display()
        ),
    )
    .expect("write engine.conf");

    let output = run_bash(
        &scripts_dir().join("uninstall.sh"),
        &[
            "--yes",
            "--config-dir",
            config_dir.to_str().expect("utf8 path"),
        ],
        &[
            ("PATH", "/usr/bin:/bin"),
            ("HOME", temp.path().to_str().expect("utf8")),
        ],
    );
    let text = combined_output(&output);
    assert!(output.status.success(), "uninstall failed: {text}");
    assert!(
        external_adb.exists(),
        "external ADB outside install_dir/bin/platform-tools MUST NOT be deleted"
    );
    assert!(text.contains("Refusing to remove ADB path"));
}

#[test]
fn migrate_dry_run_validates_config_and_redacts_secrets() {
    let url_secret = "SuperSecretUrlPass_98765";
    let url_env = format!("postgres://autodroid:{url_secret}@127.0.0.1:5432/autodroid_db");

    let out_url = run_bash(
        &scripts_dir().join("migrate.sh"),
        &["--dry-run"],
        &[("PATH", "/usr/bin:/bin"), ("DATABASE_URL", &url_env)],
    );
    let url_text = combined_output(&out_url);
    assert!(
        out_url.status.success(),
        "migrate dry-run failed: {url_text}"
    );
    assert!(url_text.contains("postgres://127.0.0.1:5432/autodroid_db"));
    assert!(url_text.contains("001_initial_schema.sql"));
    assert!(
        !url_text.contains(url_secret),
        "DATABASE_URL password leaked: {url_text}"
    );

    let split_secret = "SuperSecretSplitPass_12345";
    let out_split = run_bash(
        &scripts_dir().join("migrate.sh"),
        &["--dry-run"],
        &[
            ("PATH", "/usr/bin:/bin"),
            ("DB_HOST", "db.internal"),
            ("DB_PORT", "5433"),
            ("DB_USER", "autodroid"),
            ("DB_PASSWORD", split_secret),
            ("DB_NAME", "autodroid_prod"),
        ],
    );
    let split_text = combined_output(&out_split);
    assert!(
        out_split.status.success(),
        "migrate split dry-run failed: {split_text}"
    );
    assert!(split_text.contains("postgres://db.internal:5433/autodroid_prod"));
    assert!(!split_text.contains(split_secret));

    let out_incomplete = run_bash(
        &scripts_dir().join("migrate.sh"),
        &["--dry-run"],
        &[
            ("PATH", "/usr/bin:/bin"),
            ("DB_HOST", "db.internal"),
            ("DB_PASSWORD", split_secret),
        ],
    );
    let inc_text = combined_output(&out_incomplete);
    assert!(!out_incomplete.status.success());
    assert!(inc_text.contains("Incomplete PostgreSQL configuration"));
    assert!(!inc_text.contains(split_secret));
}

#[test]
fn service_scripts_and_package_release_dry_runs_match_contracts() {
    let engine_out = run_bash(
        &scripts_dir().join("install-autodroid-engine-service.sh"),
        &["--dry-run"],
        &[("PATH", "/usr/bin:/bin")],
    );
    let engine_text = combined_output(&engine_out);
    assert!(engine_out.status.success(), "{engine_text}");
    assert!(engine_text.contains("Environment=HOST=0.0.0.0"));
    assert!(engine_text.contains("Environment=PORT=7777"));
    assert!(engine_text.contains("User=main-server"));
    assert!(engine_text.contains("TimeoutStopSec=45"));
    assert!(engine_text.contains("KillMode=control-group"));
    assert!(engine_text.contains("autodroid-engine"));
    assert!(!engine_text.contains(".env.cloud"));

    let cloud_out = run_bash(
        &scripts_dir().join("install-autodroid-cloud-service.sh"),
        &["--dry-run"],
        &[("PATH", "/usr/bin:/bin")],
    );
    let cloud_text = combined_output(&cloud_out);
    assert!(cloud_out.status.success(), "{cloud_text}");
    assert!(cloud_text.contains("Environment=HOST=127.0.0.1"));
    assert!(cloud_text.contains("Environment=PORT=8113"));
    assert!(cloud_text.contains("User=main-server"));
    assert!(cloud_text.contains("autodroid-cloud"));
    assert!(!cloud_text.contains(".env.cloud"));

    // Verify package-release.sh creates a valid tarball and verified SHA256SUMS.
    let temp = TempDir::new().expect("temp dir");
    let target_dir = temp.path().join("target");
    let out_dir = temp.path().join("dist");
    write_executable(
        &target_dir.join("autodroid-engine"),
        "#!/bin/sh\necho engine\n",
    );
    write_executable(
        &target_dir.join("autodroid-cloud"),
        "#!/bin/sh\necho cloud\n",
    );

    let pkg_out = run_bash(
        &scripts_dir().join("package-release.sh"),
        &[
            "--skip-build",
            "--target-dir",
            target_dir.to_str().expect("utf8 target"),
            "--out-dir",
            out_dir.to_str().expect("utf8 out"),
        ],
        &[("PATH", "/usr/bin:/bin")],
    );
    let pkg_text = combined_output(&pkg_out);
    assert!(
        pkg_out.status.success(),
        "package-release failed: {pkg_text}"
    );
    assert!(out_dir.join("autodroid-linux-x64.tar.gz").exists());
    assert!(out_dir.join("SHA256SUMS").exists());
    assert!(pkg_text.contains("autodroid-linux-x64.tar.gz: OK"));
}
