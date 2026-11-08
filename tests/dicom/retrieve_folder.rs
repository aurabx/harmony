use std::path::PathBuf;

/// Finds the folder a `dicom_scu` C-GET or C-MOVE wrote to.
///
/// The backend keeps the folder off its JSON response, so the response can
/// never name a local path. Tests find it the way the backend makes it for
/// filesystem storage: `<storage root>/dimse/<folder_id>`, with `./tmp` when
/// no storage is set. With `persistent_store_scp` the backend uses
/// `<storage_dir>/<folder_id>` instead. That matches only while `storage_dir`
/// is the default `./tmp/dimse`.
pub fn retrieve_folder(json: &serde_json::Value) -> PathBuf {
    assert!(
        json.get("folder_path").is_none(),
        "the backend response must not name a local folder: {}",
        json
    );
    let folder_id = json
        .get("folder_id")
        .and_then(|v| v.as_str())
        .expect("missing folder_id");
    let root = harmony::globals::get_storage()
        .map(|storage| storage.base_path().to_path_buf())
        .unwrap_or_else(|| PathBuf::from("./tmp"));
    root.join("dimse").join(folder_id)
}
