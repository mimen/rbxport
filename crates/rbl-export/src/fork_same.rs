//! Library files the stick already has byte for byte are not written again.
//!
//! A changed cue is in `exportLibrary.db` alone. Upstream writes the other
//! library files to the stage as well, and each would then be copied aside,
//! switched and flushed for the bytes it had.
//!
//! A sync reads every library file of the stick when it begins and again just
//! before the switch, and stops if one changed in between
//! (`check_publication_catalogs`). So the digest from the first reading says
//! what the stick really holds, and no file is read once more for it. One that
//! is damaged, or that another program changed, has another digest and is
//! written.

use std::collections::BTreeMap;
use std::io::Result;
use std::path::{Path, PathBuf};

/// Writes `bytes` to the stage for `path`, unless `on_stick`, the digests from
/// the beginning of this sync, says that the stick has them there.
pub(crate) fn stage(stage: &Path, on_stick: &BTreeMap<String, Option<String>>, path: &str, bytes: &[u8]) -> Result<()> {
    if on_stick.get(path).and_then(Option::as_deref) == Some(blake3::hash(bytes).to_hex().as_str()) {
        return Ok(());
    }
    std::fs::write(stage.join(path), bytes)
}

/// The new libraries together, to be checked before the switch.
pub(crate) enum Together {
    /// Both are in the stage.
    Stage(PathBuf),
    /// `export.pdb` stays as it is on the stick. A folder on this computer has
    /// it from there and `exportLibrary.db` from the stage.
    Here(tempfile::TempDir),
}

impl Together {
    /// `named` are the songs as the libraries name them.
    pub(crate) fn new(stick: &Path, stage: &Path, root_name: &str, named: &[String]) -> Result<Self> {
        let libraries = Path::new(root_name).join("rekordbox");
        let (classic, one) = (libraries.join("export.pdb"), libraries.join("exportLibrary.db"));
        if stage.join(&classic).try_exists()? {
            return Ok(Self::Stage(stage.to_owned()));
        }
        let here = tempfile::tempdir()?;
        std::fs::create_dir_all(here.path().join(&libraries))?;
        std::fs::copy(stick.join(&classic), here.path().join(&classic))?;
        std::fs::copy(stage.join(&one), here.path().join(&one))?;
        // Verification finds a song under another name on the stick through
        // this file, and so it finds all else that is in the stage. No song
        // changes its name in this sync, since `export.pdb` would change too.
        let below = stage.strip_prefix(stick).map_err(std::io::Error::other)?;
        let named: Vec<&str> = named.iter().map(String::as_str).collect();
        let staged: BTreeMap<PathBuf, PathBuf> = crate::staged_files(stage, &named)?.into_iter().map(|path| (path.clone(), below.join(path))).collect();
        std::fs::write(here.path().join(".moves.json"), serde_json::to_vec(&staged)?)?;
        Ok(Self::Here(here))
    }

    pub(crate) fn root(&self) -> &Path {
        match self {
            Self::Stage(stage) => stage,
            Self::Here(here) => here.path(),
        }
    }
}
