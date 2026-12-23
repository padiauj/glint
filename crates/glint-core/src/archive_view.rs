use crate::archive;
use crate::error::{GlintError, Result};
use crate::persistence::{MAGIC_FOOTER, MAGIC_HEADER};
use memmap2::Mmap;
use std::fs::File;
use std::path::Path;

pub struct ArchivedView {
    mmap: Mmap,
    data_start: usize,
    data_end: usize,
}

impl ArchivedView {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let file = File::open(path.as_ref())?;
        unsafe {
            let mmap = Mmap::map(&file)?;
            // Validate header/footer
            if &mmap[0..4] != MAGIC_HEADER {
                return Err(GlintError::IndexCorrupted {
                    reason: "Invalid header magic".to_string(),
                });
            }
            let total = mmap.len();
            if total < 40 {
                return Err(GlintError::IndexCorrupted {
                    reason: "File too small".to_string(),
                });
            }
            if &mmap[total - 4..total] != MAGIC_FOOTER {
                return Err(GlintError::IndexCorrupted {
                    reason: "Invalid footer magic".to_string(),
                });
            }
            let data_start = 32;
            let data_end = total - 8;
            Ok(ArchivedView {
                mmap,
                data_start,
                data_end,
            })
        }
    }

    pub unsafe fn root<'a>(&'a self) -> &'a <archive::ArchivedIndex as rkyv::Archive>::Archived {
        let bytes = &self.mmap[self.data_start..self.data_end];
        archive::archived_root(bytes)
    }
}
