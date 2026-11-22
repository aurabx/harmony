//! Common types for DIMSE operations

use bytes::Bytes;
use dicom_dictionary_std::uids;
use dicom_object::meta::FileMetaTableBuilder;
use dicom_object::InMemDicomObject;
use futures::stream::BoxStream;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use uuid::Uuid;

/// Represents a DICOM dataset as either in-memory bytes or a file path
#[derive(Debug, Clone)]
pub enum DatasetStream {
    /// DICOM object in memory
    Memory {
        /// Raw DICOM bytes
        data: Bytes,
        /// Associated metadata
        metadata: DatasetMetadata,
    },
    /// DICOM object stored as temporary file
    File {
        /// Path to the temporary file
        path: PathBuf,
        /// Associated metadata
        metadata: DatasetMetadata,
        /// Whether to delete the file when dropped
        delete_on_drop: bool,
    },
    /// DICOM object already parsed
    Object {
        /// Parsed DICOM object
        object: InMemDicomObject,
        /// Associated metadata
        metadata: DatasetMetadata,
    },
}

/// A stream of datasets produced by a query provider, one item per dataset.
pub type BoxDatasetStream = BoxStream<'static, crate::error::Result<DatasetStream>>;

/// Wrap already collected datasets as a stream.
pub fn dataset_stream_from_vec(datasets: Vec<DatasetStream>) -> BoxDatasetStream {
    Box::pin(futures::stream::iter(datasets.into_iter().map(Ok)))
}

/// The result of a retrieve query: the datasets, and how many of them there
/// are when the provider knows that up front.
///
/// A C-GET or C-MOVE SCP needs the total to report the remaining count in its
/// Pending responses. A provider that streams from a remote source usually
/// does not know it, and then the SCP sends no Pending responses.
pub struct RetrieveStream {
    /// Number of datasets the stream is expected to yield, when known.
    pub expected_total: Option<u16>,
    /// The datasets, in the order they should be sent.
    pub datasets: BoxDatasetStream,
}

impl RetrieveStream {
    /// A retrieve result whose size is not known up front.
    pub fn new(datasets: BoxDatasetStream) -> Self {
        Self {
            expected_total: None,
            datasets,
        }
    }

    /// A retrieve result from already collected datasets. The total is known,
    /// unless it does not fit the 16-bit count the protocol carries.
    pub fn from_vec(datasets: Vec<DatasetStream>) -> Self {
        Self {
            expected_total: u16::try_from(datasets.len()).ok(),
            datasets: dataset_stream_from_vec(datasets),
        }
    }
}

/// Metadata associated with a DICOM dataset
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DatasetMetadata {
    /// Unique identifier for this dataset
    pub id: Uuid,

    /// Transfer syntax UID
    pub transfer_syntax: Option<String>,

    /// SOP Class UID
    pub sop_class_uid: Option<String>,

    /// SOP Instance UID
    pub sop_instance_uid: Option<String>,

    /// Study Instance UID
    pub study_instance_uid: Option<String>,

    /// Series Instance UID
    pub series_instance_uid: Option<String>,

    /// Patient ID
    pub patient_id: Option<String>,

    /// Timestamp when dataset was received/created
    pub timestamp: chrono::DateTime<chrono::Utc>,

    /// Size of the dataset in bytes
    pub size_bytes: Option<u64>,

    /// The calling AE title of the association that sent this dataset, for
    /// a dataset an SCP received.
    #[serde(default)]
    pub calling_ae_title: Option<String>,
}

/// DIMSE command types
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DimseCommand {
    /// C-ECHO command
    Echo,
    /// C-FIND command
    Find,
    /// C-MOVE command
    Move,
    /// C-STORE command (for future use)
    Store,
}

/// Query parameters for C-FIND operations
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FindQuery {
    /// Query level (PATIENT, STUDY, SERIES, IMAGE)
    pub query_level: QueryLevel,

    /// Query parameters as DICOM tags and values
    pub parameters: std::collections::HashMap<String, String>,

    /// Maximum number of results to return (0 = unlimited)
    pub max_results: u32,
}

/// Query parameters for C-MOVE operations
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MoveQuery {
    /// Query level (PATIENT, STUDY, SERIES, IMAGE)
    pub query_level: QueryLevel,

    /// Query parameters as DICOM tags and values
    pub parameters: std::collections::HashMap<String, String>,

    /// Destination AE Title for the move operation
    pub destination_aet: String,

    /// Priority of the move operation
    pub priority: MovePriority,
}

/// Query parameters for C-GET operations
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GetQuery {
    /// Query level (PATIENT, STUDY, SERIES, IMAGE)
    pub query_level: QueryLevel,

    /// Query parameters as DICOM tags and values
    pub parameters: std::collections::HashMap<String, String>,
}

/// DICOM query/retrieve levels
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum QueryLevel {
    /// Patient level
    Patient,
    /// Study level
    Study,
    /// Series level
    Series,
    /// Image level
    Image,
}

/// Priority levels for C-MOVE operations
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MovePriority {
    /// Low priority
    Low,
    /// Medium priority (default)
    Medium,
    /// High priority
    High,
}

/// DIMSE operation status
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DimseStatus {
    /// Operation completed successfully
    Success,
    /// Operation is pending (more responses to follow)
    Pending,
    /// Operation cancelled by user
    Cancel,
    /// Operation failed with error
    Failure(u16), // DICOM status code
    /// Warning occurred during operation
    Warning(u16), // DICOM status code
}

impl DatasetStream {
    /// Create a new in-memory dataset
    pub fn from_bytes(data: Bytes) -> Self {
        Self::Memory {
            data,
            metadata: DatasetMetadata::new(),
        }
    }

    /// Create a new file-based dataset
    pub fn from_file(path: PathBuf, delete_on_drop: bool) -> Self {
        Self::File {
            path,
            metadata: DatasetMetadata::new(),
            delete_on_drop,
        }
    }

    /// Create a new dataset from a parsed DICOM object
    pub fn from_object(object: InMemDicomObject) -> Self {
        let metadata = DatasetMetadata::from_object(&object);
        Self::Object { object, metadata }
    }

    /// Get the metadata for this dataset
    pub fn metadata(&self) -> &DatasetMetadata {
        match self {
            Self::Memory { metadata, .. } => metadata,
            Self::File { metadata, .. } => metadata,
            Self::Object { metadata, .. } => metadata,
        }
    }

    /// Get mutable metadata for this dataset
    pub fn metadata_mut(&mut self) -> &mut DatasetMetadata {
        match self {
            Self::Memory { metadata, .. } => metadata,
            Self::File { metadata, .. } => metadata,
            Self::Object { metadata, .. } => metadata,
        }
    }

    /// Convert to bytes (loading from file if necessary)
    pub async fn to_bytes(&self) -> crate::error::Result<Bytes> {
        match self {
            Self::Memory { data, .. } => Ok(data.clone()),
            Self::File { path, .. } => {
                let bytes = tokio::fs::read(path).await?;
                Ok(Bytes::from(bytes))
            }
            Self::Object { object, .. } => {
                // Serialize DICOM object to bytes using Explicit VR Little Endian
                use dicom_encoding::transfer_syntax::TransferSyntaxIndex;
                use dicom_transfer_syntax_registry::TransferSyntaxRegistry;

                let ts = TransferSyntaxRegistry
                    .get("1.2.840.10008.1.2.1") // Explicit VR Little Endian
                    .ok_or_else(|| {
                        crate::error::DimseError::internal("Transfer syntax not found")
                    })?;

                let mut buffer = Vec::new();
                object.write_dataset_with_ts(&mut buffer, ts).map_err(|e| {
                    crate::error::DimseError::internal(format!(
                        "Failed to serialize DICOM object: {}",
                        e
                    ))
                })?;

                Ok(Bytes::from(buffer))
            }
        }
    }

    /// Encode the dataset as a DICOM Part 10 file: preamble, magic code, file
    /// meta group and data set.
    ///
    /// `File` and `Memory` datasets already hold a file image and are returned
    /// as they are. `Object` datasets are written with the transfer syntax
    /// recorded in their metadata, or Explicit VR Little Endian when none is
    /// recorded.
    pub fn to_part10_bytes(&self) -> crate::error::Result<Bytes> {
        match self {
            Self::Memory { data, .. } => Ok(data.clone()),
            Self::File { path, .. } => Ok(Bytes::from(std::fs::read(path)?)),
            Self::Object { object, metadata } => {
                let ts_uid = metadata
                    .transfer_syntax
                    .as_deref()
                    .unwrap_or(uids::EXPLICIT_VR_LITTLE_ENDIAN);
                let file = object
                    .clone()
                    .with_meta(FileMetaTableBuilder::new().transfer_syntax(ts_uid))
                    .map_err(|e| {
                        crate::error::DimseError::internal(format!(
                            "Failed to build file meta information: {}",
                            e
                        ))
                    })?;
                let mut buffer = Vec::new();
                file.write_all(&mut buffer).map_err(|e| {
                    crate::error::DimseError::internal(format!(
                        "Failed to encode DICOM file: {}",
                        e
                    ))
                })?;
                Ok(Bytes::from(buffer))
            }
        }
    }

    /// Convert to a parsed DICOM object
    pub async fn to_object(&self) -> crate::error::Result<InMemDicomObject> {
        match self {
            Self::Object { object, .. } => Ok(object.clone()),
            Self::Memory { data, .. } => {
                // Parse DICOM object from memory using Explicit VR Little Endian
                use dicom_encoding::text::SpecificCharacterSet;
                use dicom_encoding::transfer_syntax::TransferSyntaxIndex;
                use dicom_transfer_syntax_registry::TransferSyntaxRegistry;
                use std::io::Cursor;

                let ts = TransferSyntaxRegistry
                    .get("1.2.840.10008.1.2.1")
                    .ok_or_else(|| {
                        crate::error::DimseError::internal("Transfer syntax not found")
                    })?;

                let cursor = Cursor::new(data.as_ref());
                InMemDicomObject::read_dataset_with_ts_cs(
                    cursor,
                    ts,
                    SpecificCharacterSet::default(),
                )
                .map_err(|e| {
                    crate::error::DimseError::internal(format!(
                        "Failed to parse DICOM object: {}",
                        e
                    ))
                })
            }
            Self::File { path, .. } => {
                // Try to read as a complete DICOM file with preamble
                match dicom_object::open_file(path) {
                    Ok(obj) => Ok(obj.into_inner()),
                    Err(_) => {
                        // Fall back to parsing as raw dataset
                        use dicom_encoding::text::SpecificCharacterSet;
                        use dicom_encoding::transfer_syntax::TransferSyntaxIndex;
                        use dicom_transfer_syntax_registry::TransferSyntaxRegistry;
                        use std::io::Cursor;

                        let bytes = std::fs::read(path).map_err(|e| {
                            crate::error::DimseError::internal(format!(
                                "Failed to read file: {}",
                                e
                            ))
                        })?;

                        let ts = TransferSyntaxRegistry
                            .get("1.2.840.10008.1.2.1")
                            .ok_or_else(|| {
                                crate::error::DimseError::internal("Transfer syntax not found")
                            })?;

                        let cursor = Cursor::new(bytes);
                        InMemDicomObject::read_dataset_with_ts_cs(
                            cursor,
                            ts,
                            SpecificCharacterSet::default(),
                        )
                        .map_err(|e| {
                            crate::error::DimseError::internal(format!(
                                "Failed to parse DICOM file: {}",
                                e
                            ))
                        })
                    }
                }
            }
        }
    }

    /// Write to a temporary file in the specified directory.
    ///
    /// The file is a valid DICOM Part 10 image (preamble, `DICM` magic, file
    /// meta group, then the dataset). Downstream consumers such as
    /// `dicom_object::open_file` and `dcmdump` require this framing; writing
    /// the raw dataset bytes here left C-STORE stages unreadable.
    ///
    /// If the write or copy fails, for example when the disk is full, the
    /// target file is removed before the error is returned. A partial file
    /// can hold PHI, and the caller only learns the path on success.
    pub async fn to_temp_file(&self, temp_dir: &std::path::Path) -> crate::error::Result<PathBuf> {
        let temp_file = temp_dir.join(format!("{}.dcm", self.metadata().id));

        let written = match self {
            Self::File { path, .. } => tokio::fs::copy(path, &temp_file).await.map(|_| ()),
            _ => {
                let bytes = self.to_part10_bytes()?;
                tokio::fs::write(&temp_file, &bytes).await
            }
        };
        if let Err(e) = written {
            remove_partial_file(&temp_file).await;
            return Err(e.into());
        }

        Ok(temp_file)
    }
}

/// Remove a file left by a failed write. A missing file means nothing was
/// written. Any other removal error is logged, because the caller is already
/// returning the write error.
async fn remove_partial_file(path: &std::path::Path) {
    match tokio::fs::remove_file(path).await {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => tracing::warn!(
            "Failed to remove the partial file {} after a failed write: {}",
            path.display(),
            e
        ),
    }
}

impl DatasetMetadata {
    /// Read the identifying UIDs of a parsed DICOM object into fresh metadata.
    pub fn from_object(object: &InMemDicomObject) -> Self {
        let text = |name: &str| {
            object
                .element_by_name(name)
                .ok()
                .and_then(|e| e.to_str().ok())
                .map(|s| s.to_string())
        };
        let mut metadata = Self::new();
        metadata.sop_class_uid = text("SOPClassUID");
        metadata.sop_instance_uid = text("SOPInstanceUID");
        metadata.study_instance_uid = text("StudyInstanceUID");
        metadata.series_instance_uid = text("SeriesInstanceUID");
        metadata.patient_id = text("PatientID");
        metadata
    }

    /// Create new metadata with a unique ID and current timestamp
    pub fn new() -> Self {
        Self {
            id: Uuid::new_v4(),
            transfer_syntax: None,
            sop_class_uid: None,
            sop_instance_uid: None,
            study_instance_uid: None,
            series_instance_uid: None,
            patient_id: None,
            timestamp: chrono::Utc::now(),
            size_bytes: None,
            calling_ae_title: None,
        }
    }
}

impl Default for DatasetMetadata {
    fn default() -> Self {
        Self::new()
    }
}

impl FindQuery {
    /// Create a new patient-level query
    pub fn patient(patient_id: Option<String>) -> Self {
        let mut parameters = std::collections::HashMap::new();
        if let Some(id) = patient_id {
            parameters.insert("PatientID".to_string(), id);
        }

        Self {
            query_level: QueryLevel::Patient,
            parameters,
            max_results: 0,
        }
    }

    /// Create a new study-level query
    pub fn study(study_instance_uid: Option<String>) -> Self {
        let mut parameters = std::collections::HashMap::new();
        if let Some(uid) = study_instance_uid {
            parameters.insert("StudyInstanceUID".to_string(), uid);
        }

        Self {
            query_level: QueryLevel::Study,
            parameters,
            max_results: 0,
        }
    }

    /// Add a query parameter
    pub fn with_parameter(mut self, tag: impl Into<String>, value: impl Into<String>) -> Self {
        self.parameters.insert(tag.into(), value.into());
        self
    }

    /// Set maximum number of results
    pub fn with_max_results(mut self, max: u32) -> Self {
        self.max_results = max;
        self
    }
}

impl MoveQuery {
    /// Create a new move query
    pub fn new(query_level: QueryLevel, destination_aet: impl Into<String>) -> Self {
        Self {
            query_level,
            parameters: std::collections::HashMap::new(),
            destination_aet: destination_aet.into(),
            priority: MovePriority::Medium,
        }
    }

    /// Add a query parameter
    pub fn with_parameter(mut self, tag: impl Into<String>, value: impl Into<String>) -> Self {
        self.parameters.insert(tag.into(), value.into());
        self
    }

    /// Set the priority
    pub fn with_priority(mut self, priority: MovePriority) -> Self {
        self.priority = priority;
        self
    }
}

impl GetQuery {
    /// Create a new get query
    pub fn new(query_level: QueryLevel) -> Self {
        Self {
            query_level,
            parameters: std::collections::HashMap::new(),
        }
    }

    /// Add a query parameter
    pub fn with_parameter(mut self, tag: impl Into<String>, value: impl Into<String>) -> Self {
        self.parameters.insert(tag.into(), value.into());
        self
    }
}

impl std::fmt::Display for QueryLevel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            QueryLevel::Patient => write!(f, "PATIENT"),
            QueryLevel::Study => write!(f, "STUDY"),
            QueryLevel::Series => write!(f, "SERIES"),
            QueryLevel::Image => write!(f, "IMAGE"),
        }
    }
}

impl std::str::FromStr for QueryLevel {
    type Err = crate::error::DimseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_uppercase().as_str() {
            "PATIENT" => Ok(QueryLevel::Patient),
            "STUDY" => Ok(QueryLevel::Study),
            "SERIES" => Ok(QueryLevel::Series),
            "IMAGE" => Ok(QueryLevel::Image),
            _ => Err(crate::error::DimseError::config(format!(
                "Invalid query level: {}",
                s
            ))),
        }
    }
}

// Implement Drop for DatasetStream to handle file cleanup
impl Drop for DatasetStream {
    fn drop(&mut self) {
        if let DatasetStream::File {
            path,
            delete_on_drop,
            ..
        } = self
        {
            if *delete_on_drop {
                let path_clone = path.clone();
                if let Err(e) = std::fs::remove_file(path) {
                    tracing::warn!(
                        "Failed to delete temporary DICOM file {:?}: {}",
                        path_clone,
                        e
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_dataset_metadata() {
        let metadata = DatasetMetadata::new();
        assert!(metadata.timestamp <= chrono::Utc::now());
        assert!(!metadata.id.is_nil());
    }

    #[test]
    fn test_find_query_builder() {
        let query = FindQuery::patient(Some("12345".to_string()))
            .with_parameter("PatientName", "DOE^JOHN")
            .with_max_results(100);

        assert_eq!(query.query_level, QueryLevel::Patient);
        assert_eq!(
            query.parameters.get("PatientID"),
            Some(&"12345".to_string())
        );
        assert_eq!(
            query.parameters.get("PatientName"),
            Some(&"DOE^JOHN".to_string())
        );
        assert_eq!(query.max_results, 100);
    }

    fn sample_object() -> InMemDicomObject {
        use dicom_core::{DataElement, PrimitiveValue, VR};
        use dicom_dictionary_std::tags;

        let mut object = InMemDicomObject::new_empty();
        object.put(DataElement::new(
            tags::SOP_CLASS_UID,
            VR::UI,
            PrimitiveValue::from(uids::SECONDARY_CAPTURE_IMAGE_STORAGE),
        ));
        object.put(DataElement::new(
            tags::SOP_INSTANCE_UID,
            VR::UI,
            PrimitiveValue::from("1.2.3.4.5.6"),
        ));
        object.put(DataElement::new(
            tags::PATIENT_NAME,
            VR::PN,
            PrimitiveValue::from("Test^Patient"),
        ));
        object
    }

    #[test]
    fn metadata_from_object_reads_the_uids() {
        let metadata = DatasetMetadata::from_object(&sample_object());
        assert_eq!(
            metadata.sop_class_uid.as_deref(),
            Some(uids::SECONDARY_CAPTURE_IMAGE_STORAGE)
        );
        assert_eq!(metadata.sop_instance_uid.as_deref(), Some("1.2.3.4.5.6"));
        assert!(metadata.study_instance_uid.is_none());
    }

    #[test]
    fn to_part10_bytes_writes_a_readable_file_in_the_recorded_transfer_syntax() {
        let mut dataset = DatasetStream::from_object(sample_object());
        dataset.metadata_mut().transfer_syntax = Some(uids::IMPLICIT_VR_LITTLE_ENDIAN.to_string());

        let bytes = dataset.to_part10_bytes().expect("encode Part 10");
        assert!(bytes.len() > 132);
        assert!(
            bytes[..128].iter().all(|b| *b == 0),
            "preamble must be zeroed"
        );
        assert_eq!(&bytes[128..132], b"DICM");

        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("instance.dcm");
        std::fs::write(&path, &bytes).expect("write file");
        let reopened = dicom_object::open_file(&path).expect("reopen Part 10 file");
        assert_eq!(
            reopened.meta().transfer_syntax(),
            uids::IMPLICIT_VR_LITTLE_ENDIAN
        );
        assert_eq!(
            reopened.meta().media_storage_sop_instance_uid(),
            "1.2.3.4.5.6"
        );
        let name = reopened
            .element_by_name("PatientName")
            .expect("patient name")
            .to_str()
            .expect("text");
        assert_eq!(name.trim(), "Test^Patient");
    }

    #[tokio::test]
    async fn to_temp_file_leaves_no_target_when_the_copy_fails() {
        let dir = tempfile::tempdir().expect("temp dir");
        let dataset = DatasetStream::from_file(dir.path().join("missing-source.dcm"), false);
        let target = dir.path().join(format!("{}.dcm", dataset.metadata().id));
        // A partial file as an interrupted copy would leave it. A copy from a
        // missing source fails, which is the failure this test can cause on
        // demand.
        std::fs::write(&target, b"partial").expect("write partial target");

        dataset
            .to_temp_file(dir.path())
            .await
            .expect_err("the source is missing, so the copy must fail");

        assert!(
            !target.exists(),
            "a failed copy must not leave the target behind: {}",
            target.display()
        );
    }

    #[tokio::test]
    async fn to_temp_file_writes_a_readable_part10_file() {
        let mut dataset = DatasetStream::from_object(sample_object());
        dataset.metadata_mut().transfer_syntax = Some(uids::EXPLICIT_VR_LITTLE_ENDIAN.to_string());

        let dir = tempfile::tempdir().expect("temp dir");
        let path = dataset
            .to_temp_file(dir.path())
            .await
            .expect("write temp file");

        let bytes = std::fs::read(&path).expect("read written file");
        assert!(
            bytes.len() > 132,
            "file too short to hold preamble and magic"
        );
        assert!(
            bytes[..128].iter().all(|b| *b == 0),
            "preamble must be zeroed"
        );
        assert_eq!(&bytes[128..132], b"DICM", "missing DICM magic");

        let reopened = dicom_object::open_file(&path).expect("reopen Part 10 file");
        assert_eq!(
            reopened.meta().media_storage_sop_instance_uid(),
            "1.2.3.4.5.6"
        );
    }

    #[test]
    fn test_query_level_parsing() {
        assert_eq!(
            "PATIENT".parse::<QueryLevel>().unwrap(),
            QueryLevel::Patient
        );
        assert_eq!("study".parse::<QueryLevel>().unwrap(), QueryLevel::Study);
        assert!("INVALID".parse::<QueryLevel>().is_err());
    }
}
