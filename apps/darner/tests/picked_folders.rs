//! F1's DARNER FOLDER and SHADER CACHE FOLDER (`darner_core::folders`): the next start uses the
//! picked folders and moves the old ones' files once; a folder set in Windows wins and moves
//! nothing.

use std::{fs, path::Path, process::Command};

fn command(tmp: &Path, local: &Path) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_darner"));
    c.current_dir(tmp)
        .env("LOCALAPPDATA", local)
        .env_remove("DARNER_HOME")
        .env_remove("DARNER_HOME_PICKED")
        .env_remove("DARNER_CACHE_DIR_PICKED")
        .env_remove("DARNER_CONFIG")
        .env_remove("DARNER_CACHE_DIR")
        .env_remove("DARNER_DATA_DIR")
        .env_remove("DARNER_LOG_FILE");
    c
}

fn darner(tmp: &Path, local: &Path) -> Command {
    let input = tmp.join("empty");
    fs::create_dir_all(&input).unwrap();
    let mut c = command(tmp, local);
    c.args(["translate", "--warm", "all"]).arg(input);
    c
}

fn check_home(tmp: &Path, local: &Path, expected: &Path) {
    let output = command(tmp, local).arg("config").output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    let data = stdout.lines().find_map(|line| line.strip_prefix("data_dir    : ")).unwrap();
    assert_eq!(Path::new(data), expected.join("data"), "{stdout}");
}

fn old_home(local: &Path) -> std::path::PathBuf {
    let old = local.join("darner");
    fs::create_dir_all(old.join("data/saves")).unwrap();
    fs::create_dir_all(old.join("cache/shaders")).unwrap();
    fs::write(old.join("darner-settings.txt"), "DARNER_MENU_DLSS=quality\r\n").unwrap();
    fs::write(old.join("data/saves/slot1"), "save").unwrap();
    fs::write(old.join("cache/shaders/made.bin"), "shader").unwrap();
    old
}

#[test]
fn a_picked_home_gets_the_files_and_the_cache_once() {
    let tmp = tempfile::tempdir().unwrap();
    let local = tmp.path().join("AppData");
    let old = old_home(&local);
    let new = tmp.path().join("D").join("darner");
    fs::write(
        old.join("folders.txt"),
        format!(
            "DARNER_HOME={}\r\nDARNER_CACHE_DIR=\r\nMOVE_HOME_FROM={}\r\nMOVE_CACHE_FROM={}\r\n",
            new.display(),
            old.display(),
            old.join("cache").display()
        ),
    )
    .unwrap();

    let output = darner(tmp.path(), &local).output().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(fs::read_to_string(new.join("data/saves/slot1")).unwrap(), "save");
    assert!(new.join("darner-settings.txt").is_file());
    assert_eq!(fs::read_to_string(new.join("cache/shaders/made.bin")).unwrap(), "shader");
    assert!(!old.join("cache").exists(), "the cache is moved");
    assert!(old.join("data/saves/slot1").is_file(), "the saves are copied, the old ones kept");
    let file = fs::read_to_string(old.join("folders.txt")).unwrap();
    assert!(!file.contains("MOVE_"), "{file}");
    assert!(file.contains(&format!("DARNER_HOME={}", new.display())), "{file}");

    // The next start uses the folder and moves nothing again.
    let output = darner(tmp.path(), &local).output().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(!String::from_utf8_lossy(&output.stdout).contains("Shader cache:"));
}

#[test]
fn a_folder_set_in_windows_wins_and_nothing_moves() {
    let tmp = tempfile::tempdir().unwrap();
    let local = tmp.path().join("AppData");
    let old = old_home(&local);
    let picked = tmp.path().join("picked-cache");
    let windows = tmp.path().join("windows-home");
    fs::write(
        old.join("folders.txt"),
        format!("DARNER_CACHE_DIR={}\r\nMOVE_CACHE_FROM={}\r\n", picked.display(), old.join("cache").display()),
    )
    .unwrap();

    let output = darner(tmp.path(), &local).env("DARNER_HOME", &windows).output().unwrap();
    assert!(output.status.success(), "{output:?}");
    // The picked cache is moved to: it is no folder of Windows'.
    assert_eq!(fs::read_to_string(picked.join("shaders/made.bin")).unwrap(), "shader");
    assert!(!windows.join("data").exists(), "nothing is copied into a home set in Windows");
}

#[test]
fn a_cache_in_a_home_set_in_windows_waits() {
    let tmp = tempfile::tempdir().unwrap();
    let local = tmp.path().join("AppData");
    let old = old_home(&local);
    let windows = tmp.path().join("windows-home");
    let new = tmp.path().join("D").join("darner");
    fs::write(
        old.join("folders.txt"),
        format!(
            "DARNER_HOME={}\r\nMOVE_HOME_FROM={}\r\nMOVE_CACHE_FROM={}\r\n",
            new.display(),
            old.display(),
            old.join("cache").display()
        ),
    )
    .unwrap();

    let output = darner(tmp.path(), &local).env("DARNER_HOME", &windows).output().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(old.join("cache/shaders/made.bin").is_file());
    assert!(!new.exists() && !windows.join("cache/shaders/made.bin").exists());
    let file = fs::read_to_string(old.join("folders.txt")).unwrap();
    assert!(file.contains("MOVE_HOME_FROM") && file.contains("MOVE_CACHE_FROM"), "the moves wait: {file}");
}

fn configure_paths(tmp: &Path, cache: &Path, data: &Path) {
    fs::create_dir_all(data.join("saves")).unwrap();
    fs::write(data.join("saves/slot1"), "save").unwrap();
    fs::write(
        tmp.join("darner.toml"),
        format!("[paths]\ncache_dir = '{}'\ndata_dir = '{}'\n", cache.display(), data.display()),
    )
    .unwrap();
}

#[test]
fn a_cache_pick_leaves_saves_in_a_configured_data_folder() {
    let tmp = tempfile::tempdir().unwrap();
    let local = tmp.path().join("AppData");
    let home = local.join("darner");
    let data = home.join("cache");
    let cache = tmp.path().join("configured-cache");
    let picked = tmp.path().join("picked-cache");
    configure_paths(tmp.path(), &cache, &data);
    fs::create_dir_all(cache.join("shaders")).unwrap();
    fs::write(cache.join("shaders/made.bin"), "shader").unwrap();
    // An older F1 menu assumed the cache lived under the home folder.
    fs::write(
        home.join("folders.txt"),
        format!("DARNER_CACHE_DIR={}\nMOVE_CACHE_FROM={}\n", picked.display(), data.display()),
    )
    .unwrap();

    let output = darner(tmp.path(), &local).output().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(data.join("saves/slot1").is_file(), "moving the cache took the save");
    assert_eq!(fs::read_to_string(data.join("saves/slot1")).unwrap(), "save");
    assert!(!picked.join("saves/slot1").exists());
    assert_eq!(fs::read_to_string(cache.join("shaders/made.bin")).unwrap(), "shader");
}

#[test]
fn resetting_a_cache_pick_moves_shaders_back_to_the_toml_cache() {
    let tmp = tempfile::tempdir().unwrap();
    let local = tmp.path().join("AppData");
    let home = local.join("darner");
    let data = home.join("cache");
    let cache = tmp.path().join("configured-cache");
    let old = tmp.path().join("previous-pick");
    configure_paths(tmp.path(), &cache, &data);
    fs::create_dir_all(old.join("shaders")).unwrap();
    fs::write(old.join("shaders/made.bin"), "shader").unwrap();
    fs::write(home.join("folders.txt"), format!("DARNER_CACHE_DIR=\nMOVE_CACHE_FROM={}\n", old.display())).unwrap();

    let output = darner(tmp.path(), &local).output().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(fs::read_to_string(cache.join("shaders/made.bin")).unwrap(), "shader");
    assert!(!old.exists());
    assert_eq!(fs::read_to_string(data.join("saves/slot1")).unwrap(), "save");
}

#[test]
fn a_cache_pick_inside_the_save_folder_leaves_the_old_cache_in_place() {
    let tmp = tempfile::tempdir().unwrap();
    let local = tmp.path().join("AppData");
    let home = local.join("darner");
    let data = home.join("data");
    let cache = tmp.path().join("configured-cache");
    let picked = data.join("saves/cache");
    configure_paths(tmp.path(), &cache, &data);
    fs::create_dir_all(cache.join("shaders")).unwrap();
    fs::write(cache.join("shaders/made.bin"), "shader").unwrap();
    fs::write(
        home.join("folders.txt"),
        format!("DARNER_CACHE_DIR={}\nMOVE_CACHE_FROM={}\n", picked.display(), cache.display()),
    )
    .unwrap();

    let output = darner(tmp.path(), &local).output().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(fs::read_to_string(cache.join("shaders/made.bin")).unwrap(), "shader");
    assert!(!picked.join("shaders/made.bin").exists());
    assert_eq!(fs::read_to_string(data.join("saves/slot1")).unwrap(), "save");
}

#[test]
fn an_interrupted_home_move_retries_without_replacing_newer_saves() {
    let tmp = tempfile::tempdir().unwrap();
    let local = tmp.path().join("AppData");
    let old = old_home(&local);
    let new = tmp.path().join("picked-home");
    let folders = old.join("folders.txt");
    fs::create_dir_all(old.join("data/saves/profile")).unwrap();
    fs::write(old.join("data/saves/profile/slot2"), "original save").unwrap();
    fs::create_dir_all(new.join("data/saves")).unwrap();
    fs::write(new.join("data/saves/slot1"), "newer destination save").unwrap();
    let obstruction = new.join("data/saves/profile");
    fs::write(&obstruction, "in the way").unwrap();
    fs::write(
        &folders,
        format!("DARNER_HOME={}\nMOVE_HOME_FROM={}\nMOVE_CACHE_FROM={}\n",
            new.display(), old.display(), old.join("cache").display()),
    ).unwrap();

    check_home(tmp.path(), &local, &old);
    let pending = fs::read_to_string(&folders).unwrap();
    assert!(pending.contains("MOVE_HOME_FROM=") && pending.contains("MOVE_CACHE_FROM="), "{pending}");
    assert!(old.join("cache/shaders/made.bin").is_file());
    assert!(!new.join("darner-settings.txt").exists());

    fs::remove_file(obstruction).unwrap();
    fs::write(old.join("darner-settings.txt"), "settings changed in the old home").unwrap();
    fs::write(old.join("data/saves/profile/slot2"), "saved during the retry").unwrap();
    check_home(tmp.path(), &local, &new);
    assert_eq!(fs::read_to_string(new.join("darner-settings.txt")).unwrap(), "settings changed in the old home");
    assert_eq!(fs::read_to_string(new.join("data/saves/profile/slot2")).unwrap(), "saved during the retry");
    assert_eq!(fs::read_to_string(new.join("data/saves/slot1")).unwrap(), "newer destination save");
    assert!(new.join("cache/shaders/made.bin").is_file());
    assert!(!fs::read_to_string(folders).unwrap().contains("MOVE_"));
}

#[test]
fn an_unavailable_home_waits_while_an_independent_cache_moves() {
    let tmp = tempfile::tempdir().unwrap();
    let local = tmp.path().join("AppData");
    let default = old_home(&local);
    let old = tmp.path().join("offline-home");
    let cache = tmp.path().join("picked-cache");
    let folders = default.join("folders.txt");
    // An empty home pick resets to the default. The previous home is on an unavailable drive.
    fs::write(
        &folders,
        format!("DARNER_HOME=\nMOVE_HOME_FROM={}\nDARNER_CACHE_DIR={}\nMOVE_CACHE_FROM={}\n",
            old.display(), cache.display(), default.join("cache").display()),
    ).unwrap();

    check_home(tmp.path(), &local, &old);
    let pending = fs::read_to_string(&folders).unwrap();
    assert!(pending.contains("MOVE_HOME_FROM=") && !pending.contains("MOVE_CACHE_FROM="), "{pending}");
    assert_eq!(fs::read_to_string(cache.join("shaders/made.bin")).unwrap(), "shader");

    fs::create_dir_all(old.join("data/saves")).unwrap();
    fs::write(old.join("data/saves/slot2"), "returned save").unwrap();
    check_home(tmp.path(), &local, &default);
    assert_eq!(fs::read_to_string(default.join("data/saves/slot2")).unwrap(), "returned save");
    assert!(!fs::read_to_string(folders).unwrap().contains("MOVE_"));
}
