use std::fs;
use std::path::{Path, PathBuf};

use audio_native::voice_reference::{
    VoiceIndexBackend, VoiceLine, VoiceReferenceRequest, discover_archives,
    load_cached_voice_reference, rebase_archive_paths,
};

const FOREIGN: &str = r"C:\Games\Fallout 4\Data\Fallout4 - Voices.ba2";

fn row(archive_path: &str, filename: &str) -> VoiceLine {
    VoiceLine {
        game: "fo4".into(),
        plugin: "Fallout4.esm".into(),
        info_form_id: "00112D18".into(),
        response_number: 1,
        response_text: "The moving walkway is ending.".into(),
        response_filename: filename.into(),
        voice_type: "announcer_airportvoice".into(),
        archive_path: archive_path.into(),
        member_path: format!("sound/voice/fallout4.esm/announcer_airportvoice/{filename}"),
        topic_form_id: "0001A0B2".into(),
        topic_text: "Topic".into(),
        ..Default::default()
    }
}

struct StubBackend(Vec<VoiceLine>);

impl VoiceIndexBackend for StubBackend {
    fn build_index(&self, _: &Path, _: &str, _: &Path, _: &Path, _: &str, _: &str, _: &[String], _: &[String], _: bool) -> Result<bool, String> {
        Ok(false)
    }
    fn read_index(&self, _: &Path) -> Result<Vec<VoiceLine>, String> {
        Ok(self.0.clone())
    }
}

fn game_dir(root: &Path, archives: &[&str]) -> PathBuf {
    let data = root.join("Data");
    fs::create_dir_all(&data).unwrap();
    for name in archives {
        fs::write(data.join(name), b"BTDX").unwrap();
    }
    data
}

fn db_dir(root: &Path) -> PathBuf {
    let db = root.join("db");
    fs::create_dir_all(&db).unwrap();
    fs::write(db.join("fo4_voice_reference.db"), b"").unwrap();
    db
}

fn names(paths: Vec<PathBuf>) -> Vec<String> {
    paths.iter().map(|p| p.file_name().unwrap().to_string_lossy().into_owned()).collect()
}

#[test]
fn rebase_reports_local_archive_path_whether_present_or_absent() {
    let tmp = tempfile::tempdir().unwrap();
    let present = tmp.path().join("present");
    fs::create_dir_all(&present).unwrap();
    let data = game_dir(&present, &["Fallout4 - Voices.ba2"]);
    let backend = StubBackend(vec![row(FOREIGN, "00112d18_1.fuz")]);
    let db = db_dir(&present);
    let mut request = VoiceReferenceRequest::new("fo4", &data);
    request.db_dir = Some(&db);
    let index = load_cached_voice_reference(&request, &backend).unwrap().unwrap();
    assert_eq!(index.lines[0].archive_path, data.join("Fallout4 - Voices.ba2").display().to_string());

    let absent = tmp.path().join("absent");
    fs::create_dir_all(&absent).unwrap();
    let absent_data = game_dir(&absent, &[]);
    let absent_db = db_dir(&absent);
    let mut request = VoiceReferenceRequest::new("fo4", &absent_data);
    request.db_dir = Some(&absent_db);
    let index = load_cached_voice_reference(&request, &backend).unwrap().unwrap();
    assert_eq!(index.lines[0].archive_path, absent_data.join("Fallout4 - Voices.ba2").display().to_string());
    assert!(!index.lines[0].archive_path.contains(r"C:\Games"));
}

#[test]
fn rebase_handles_posix_and_windows_separators() {
    let tmp = tempfile::tempdir().unwrap();
    let data = game_dir(tmp.path(), &["Fallout4 - Voices.ba2"]);
    let local = data.join("Fallout4 - Voices.ba2");
    let mut lines = vec![
        row(FOREIGN, "a.fuz"),
        row("/mnt/games/fo4/Data/Fallout4 - Voices.ba2", "b.fuz"),
        row("", "c.fuz"),
    ];
    rebase_archive_paths(&mut lines, &data, std::slice::from_ref(&local));
    assert_eq!(lines[0].archive_path, local.display().to_string());
    assert_eq!(lines[1].archive_path, local.display().to_string());
    assert_eq!(lines[2].archive_path, "");
}

#[test]
fn numbered_and_untagged_archives_are_kept() {
    let tmp = tempfile::tempdir().unwrap();
    let numbered = game_dir(&tmp.path().join("numbered"), &["Skyrim - Voices_en0.bsa", "Skyrim - Voices_de0.bsa"]);
    assert_eq!(names(discover_archives(&numbered, "English")), ["Skyrim - Voices_en0.bsa"]);

    let untagged = game_dir(
        &tmp.path().join("untagged"),
        &[
            "Fallout4 - Voices.ba2",
            "Fallout - Voices1.bsa",
            "Starfield - Voices01.ba2",
            "Starfield - VoicesPatch.ba2",
            "Fallout4 - Textures1.ba2",
        ],
    );
    assert_eq!(
        names(discover_archives(&untagged, "English")),
        [
            "Fallout - Voices1.bsa",
            "Fallout4 - Textures1.ba2",
            "Fallout4 - Voices.ba2",
            "Starfield - Voices01.ba2",
            "Starfield - VoicesPatch.ba2"
        ]
    );
}

#[test]
fn language_selects_matching_or_falls_back_to_english() {
    let tmp = tempfile::tempdir().unwrap();
    let data = game_dir(tmp.path(), &["SFBGS003 - Voices_en.ba2", "SFBGS003 - Voices_de.ba2"]);
    assert_eq!(names(discover_archives(&data, "German")), ["SFBGS003 - Voices_de.ba2"]);
    assert_eq!(names(discover_archives(&data, "Klingon")), ["SFBGS003 - Voices_en.ba2"]);
    assert!(discover_archives(&tmp.path().join("nope"), "English").is_empty());
}
