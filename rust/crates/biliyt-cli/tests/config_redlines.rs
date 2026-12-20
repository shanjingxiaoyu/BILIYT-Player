use biliyt_runtime::config_check::{
    check_input_conf_forbidden_bindings, check_mpv_conf_profile_ordering,
};
use biliyt_runtime::config_merge::{merge_mpv_configs, prepare_runtime_config_dir};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static CFG_TMP_SEQ: AtomicUsize = AtomicUsize::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let seq = CFG_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "biliyt-cfg-test-{label}-{}-{nanos}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn rust_config_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("config")
}

#[test]
fn real_split_mpv_confs_satisfy_redline_10() {
    let dir = rust_config_dir();
    for name in ["mpv-common.conf", "mpv-windows.conf", "mpv-linux.conf"] {
        let path = dir.join(name);
        let content = fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("读取 {} 失败: {e}", path.display()));
        let violations = check_mpv_conf_profile_ordering(&content);
        assert!(
            violations.is_empty(),
            "{name} 违反红线 10:\n{violations:#?}"
        );
    }
}

#[test]
fn real_input_conf_satisfies_redline_14() {
    let path = rust_config_dir().join("input.conf");
    let content =
        fs::read_to_string(&path).unwrap_or_else(|e| panic!("读取 {} 失败: {e}", path.display()));
    let violations = check_input_conf_forbidden_bindings(&content);
    assert!(
        violations.is_empty(),
        "input.conf 违反红线 14:\n{violations:#?}"
    );
}

#[test]
fn mpv_conf_checker_catches_misplaced_globals_and_bad_headers() {
    let bad = "\
vo=gpu-next
[HLG]
profile-cond=get(\"video-params/gamma\") == \"hlg\"
profile-restore=copy
tone-mapping=bt.2390
target-peak=800
volume=80
audio-exclusive=yes
audio-spdif=ac3
custom-future-profile-opt=yes
cache=yes
keep-open=yes
hwdec=auto-safe
ao=wasapi
vo=null
wasapi-exclusive-buffer=50000
force-window=immediate
";
    let v = check_mpv_conf_profile_ordering(bad);
    assert_eq!(
        v.len(),
        7,
        "应抓出 7 个掉进 [HLG] 的已知全局选项（放行合法 profile 键）: {v:#?}"
    );
    assert!(v
        .iter()
        .any(|x| x.message.contains("cache") && x.line_no == 11));
    assert!(v
        .iter()
        .any(|x| x.message.contains("keep-open") && x.line_no == 12));
    assert!(v
        .iter()
        .any(|x| x.message.contains("hwdec") && x.line_no == 13));
    assert!(v
        .iter()
        .any(|x| x.message.contains("ao") && x.line_no == 14));
    assert!(v
        .iter()
        .any(|x| x.message.contains("vo") && x.line_no == 15));
    assert!(v
        .iter()
        .any(|x| x.message.contains("wasapi-exclusive-buffer") && x.line_no == 16));
    assert!(v
        .iter()
        .any(|x| x.message.contains("force-window") && x.line_no == 17));

    let bad_headers = "\
[]
[HDR10
[HLG] extra
";
    let hv = check_mpv_conf_profile_ordering(bad_headers);
    assert_eq!(hv.len(), 3, "应抓出 3 个畸形段头: {hv:#?}");
}

#[test]
fn input_conf_checker_catches_forbidden_keys_without_false_positives() {
    let bad = "\
# RIGHT seek 5
# MBTN_LEFT cycle pause
SPACE cycle pause
Ctrl+RIGHT script-binding bili_ipc/bili-next-episode
RIGHT seek 5
  mbtn_left cycle pause
MBTN_LEFT_DBL cycle fullscreen
";
    let v = check_input_conf_forbidden_bindings(bad);
    assert_eq!(v.len(), 3, "应恰好抓出 3 个违规绑定: {v:#?}");
    assert_eq!(v[0].line_no, 5);
    assert_eq!(v[1].line_no, 6);
    assert_eq!(v[2].line_no, 7);
}

#[test]
fn merge_real_common_with_windows_and_linux_passes_redline_10() {
    let dir = rust_config_dir();
    let common = fs::read_to_string(dir.join("mpv-common.conf")).unwrap();
    let win = fs::read_to_string(dir.join("mpv-windows.conf")).unwrap();
    let linux = fs::read_to_string(dir.join("mpv-linux.conf")).unwrap();

    let merged_win = merge_mpv_configs(&common, &win, "mpv-windows.conf").unwrap();
    assert!(
        check_mpv_conf_profile_ordering(&merged_win).is_empty(),
        "合并后的 Windows mpv.conf 违反红线 10:\n{merged_win}"
    );
    for needle in [
        "vo=gpu-next",
        "keep-open=yes",
        "gpu-api=d3d11",
        "ao=wasapi",
        "wasapi-exclusive-buffer=50000",
        "[HDR10]",
        "[HLG]",
        "[Audio-BitPerfect]",
        "[Audio-Passthrough]",
        "[Audio-DolbyAccess]",
    ] {
        assert!(merged_win.contains(needle), "Windows 合并缺少: {needle}");
    }
    // 所有全局项必须排在第一个 [HDR10] 之前
    let first_prof = merged_win.find("[HDR10]").unwrap();
    assert!(merged_win.find("gpu-api=d3d11").unwrap() < first_prof);
    assert!(merged_win.find("wasapi-exclusive-buffer=50000").unwrap() < first_prof);

    let merged_linux = merge_mpv_configs(&common, &linux, "mpv-linux.conf").unwrap();
    assert!(
        check_mpv_conf_profile_ordering(&merged_linux).is_empty(),
        "合并后的 Linux mpv.conf 违反红线 10:\n{merged_linux}"
    );
    for needle in [
        "vo=gpu-next",
        "keep-open=yes",
        "gpu-api=auto",
        "ao=pipewire,pulse,alsa",
        "[HDR10]",
        "[HLG]",
    ] {
        assert!(merged_linux.contains(needle), "Linux 合并缺少: {needle}");
    }
    assert!(!merged_linux.contains("wasapi"));
    let first_prof_l = merged_linux.find("[HDR10]").unwrap();
    assert!(merged_linux.find("gpu-api=auto").unwrap() < first_prof_l);
    assert!(merged_linux.find("ao=pipewire,pulse,alsa").unwrap() < first_prof_l);
}

#[test]
fn merge_platform_overrides_common_global_and_profile() {
    let common = "\
vo=gpu-next
tone-mapping=spline
volume=100
[HDR10]
profile-cond=get(\"video-params/gamma\") == \"pq\"
profile-restore=copy
tone-mapping=spline
";
    let platform = "\
# 大小写不同也应覆盖同名全局项
TONE-MAPPING=bt.2390
ao=pipewire
[HDR10]
profile-cond=get(\"video-params/gamma\") == \"pq\"
profile-restore=copy
tone-mapping=mobius
";
    let merged = merge_mpv_configs(common, platform, "mpv-test.conf").unwrap();
    assert!(check_mpv_conf_profile_ordering(&merged).is_empty());
    let first_prof = merged.find("[HDR10]").unwrap();
    let global_part = &merged[..first_prof];
    assert_eq!(
        global_part
            .lines()
            .filter(|l| l.to_ascii_lowercase().starts_with("tone-mapping="))
            .count(),
        1,
        "同名全局项应只保留覆盖后的一条:\n{global_part}"
    );
    assert!(global_part.contains("TONE-MAPPING=bt.2390"));
    assert!(!global_part.contains("tone-mapping=spline"));
    assert!(global_part.contains("volume=100"));
    assert!(global_part.contains("ao=pipewire"));
    assert_eq!(merged.matches("[HDR10]").count(), 1);
    assert!(merged[first_prof..].contains("tone-mapping=mobius"));
}

#[test]
fn merge_rejects_redline_10_violations_and_bad_headers() {
    let bad_common = "\
vo=gpu-next
[HLG]
profile-restore=copy
cache=yes
";
    let good_plat = "ao=pipewire\n";
    let err1 = merge_mpv_configs(bad_common, good_plat, "mpv-linux.conf").unwrap_err();
    assert!(err1.contains("mpv-common.conf") && err1.contains("cache"));

    let bad_plat = "\
[HDR10
ao=pipewire
";
    let good_common = "vo=gpu-next\n";
    let err2 = merge_mpv_configs(good_common, bad_plat, "mpv-linux.conf").unwrap_err();
    assert!(err2.contains("mpv-linux.conf"));
}

#[test]
fn prepare_runtime_dir_merges_without_touching_source_and_respects_existing() {
    let tmp = TempDir::new("prepare");
    let src = tmp.path().join("src");
    let runtime = tmp.path().join("runtime");
    fs::create_dir_all(src.join("scripts")).unwrap();
    fs::write(
        src.join("mpv-common.conf"),
        "vo=gpu-next\nkeep-open=yes\n[HDR10]\nprofile-restore=copy\ntone-mapping=spline\n",
    )
    .unwrap();
    fs::write(src.join("mpv-linux.conf"), "ao=pipewire\n").unwrap();
    fs::write(src.join("input.conf"), "SPACE cycle pause\n").unwrap();
    fs::write(src.join("scripts/click-handler.lua"), "-- click\n").unwrap();
    fs::write(src.join("scripts/bili-ipc.lua"), "-- ipc\n").unwrap();

    // 1) 无现成 mpv.conf：合并到 runtime，不回写 src，复制 input.conf 与 scripts/
    let prep = prepare_runtime_config_dir(&src, "mpv-linux.conf", Some(&runtime)).unwrap();
    assert!(!prep.used_existing_mpv_conf);
    assert_eq!(prep.dir, runtime);
    assert!(!src.join("mpv.conf").exists(), "不应写回源配置目录");
    assert!(runtime.join("mpv.conf").is_file());
    assert!(runtime.join("input.conf").is_file());
    assert!(runtime.join("scripts/click-handler.lua").is_file());
    assert!(
        !runtime.join("scripts/bili-ipc.lua").exists(),
        "bili-ipc.lua 应排除复制，只走显式 --script= 加载一次"
    );
    let merged = fs::read_to_string(runtime.join("mpv.conf")).unwrap();
    assert!(check_mpv_conf_profile_ordering(&merged).is_empty());
    assert!(merged.contains("vo=gpu-next") && merged.contains("ao=pipewire"));

    // 2) 已有现成 mpv.conf：直接沿用 src，不覆盖
    let custom_text = "# user custom\nvo=null\n";
    let src_custom = tmp.path().join("src-custom");
    let runtime_unused = tmp.path().join("runtime-unused");
    fs::create_dir_all(&src_custom).unwrap();
    fs::write(src_custom.join("mpv.conf"), custom_text).unwrap();
    let prep2 =
        prepare_runtime_config_dir(&src_custom, "mpv-linux.conf", Some(&runtime_unused)).unwrap();
    assert!(prep2.used_existing_mpv_conf);
    assert_eq!(prep2.dir, src_custom);
    assert_eq!(
        fs::read_to_string(src_custom.join("mpv.conf")).unwrap(),
        custom_text
    );
    assert!(!runtime_unused.exists());

    // 3) 既无 mpv.conf 也无 mpv-common.conf：明确报错
    let empty = tmp.path().join("empty");
    fs::create_dir_all(&empty).unwrap();
    assert!(prepare_runtime_config_dir(&empty, "mpv-linux.conf", Some(&runtime)).is_err());
}
