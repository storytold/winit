use std::fmt;

const MAX_DOCUMENTS: usize = 64;
const MAX_URL_BYTES: usize = 16 * 1024;
const MAX_PATH_BYTES: usize = 4096;

/// Why a URL delivered by AppKit could not be handed to the document handler.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum OpenDocumentError {
    /// The URL is not a file URL with an empty or localhost authority.
    NonLocalFileUrl,
    /// The URL cannot represent an absolute local filesystem path.
    InvalidPath,
    /// The URL or its filesystem representation exceeds the intake size limit.
    PathTooLong,
    /// One delivery contained more documents than the intake limit.
    TooManyDocuments {
        /// Number of trailing URLs skipped without inspection.
        skipped: usize,
    },
}

impl fmt::Display for OpenDocumentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NonLocalFileUrl => f.write_str("Expected a local file URL"),
            Self::InvalidPath => f.write_str("Invalid document path"),
            Self::PathTooLong => f.write_str("Document URL or path exceeds the size limit"),
            Self::TooManyDocuments { skipped } => {
                write!(f, "Skipped {skipped} excess document URLs")
            },
        }
    }
}

impl std::error::Error for OpenDocumentError {}

// Check the original authority before asking Foundation for a path: conversion alone
// can discard the host. Leave percent decoding and the filesystem spelling to macOS.
fn validate_url(url: &[u8]) -> Result<(), OpenDocumentError> {
    if url.len() > MAX_URL_BYTES {
        return Err(OpenDocumentError::PathTooLong);
    }
    let scheme = url.get(..5).ok_or(OpenDocumentError::NonLocalFileUrl)?;
    if !scheme.eq_ignore_ascii_case(b"file:") {
        return Err(OpenDocumentError::NonLocalFileUrl);
    }
    let rest = &url[scheme.len()..];
    let path = if let Some(authority_path) = rest.strip_prefix(b"//") {
        let end = authority_path.iter().position(|&b| b == b'/').unwrap_or(authority_path.len());
        let (host, path) = authority_path.split_at(end);
        if !host.is_empty() && !host.eq_ignore_ascii_case(b"localhost") {
            return Err(OpenDocumentError::NonLocalFileUrl);
        }
        path
    } else {
        rest
    };
    if !path.starts_with(b"/") || path.starts_with(b"//") {
        return Err(OpenDocumentError::InvalidPath);
    }
    let mut bytes = path.iter().copied();
    while let Some(b) = bytes.next() {
        match b {
            0 | b'?' | b'#' => return Err(OpenDocumentError::InvalidPath),
            b'%' => match (bytes.next(), bytes.next()) {
                (Some(h), Some(l))
                    if h.is_ascii_hexdigit() && l.is_ascii_hexdigit() && (h, l) != (b'0', b'0') => {
                },
                _ => return Err(OpenDocumentError::InvalidPath),
            },
            _ => {},
        }
    }
    Ok(())
}

fn deliver<T>(
    count: usize,
    mut decode: impl FnMut(usize) -> Result<T, OpenDocumentError>,
    mut submit: impl FnMut(Result<T, OpenDocumentError>),
) {
    let end = count.min(MAX_DOCUMENTS);
    for i in 0..end {
        submit(decode(i));
    }
    if count > end {
        submit(Err(OpenDocumentError::TooManyDocuments { skipped: count - end }));
    }
}

#[cfg(unix)]
fn filesystem_path(buffer: &[u8]) -> Result<std::path::PathBuf, OpenDocumentError> {
    use std::ffi::{CStr, OsStr};
    use std::os::unix::ffi::OsStrExt;

    let bytes =
        CStr::from_bytes_until_nul(buffer).map_err(|_| OpenDocumentError::InvalidPath)?.to_bytes();
    if bytes.len() > MAX_PATH_BYTES {
        return Err(OpenDocumentError::PathTooLong);
    }
    if !bytes.starts_with(b"/") || bytes.starts_with(b"//") {
        return Err(OpenDocumentError::InvalidPath);
    }
    Ok(OsStr::from_bytes(bytes).into())
}

#[cfg(target_os = "macos")]
pub(crate) mod native {
    use std::path::PathBuf;

    use core_foundation::base::CFIndex;
    use core_foundation::string::CFStringGetLength;
    use core_foundation::url::{
        CFURLGetBaseURL, CFURLGetBytes, CFURLGetFileSystemRepresentation, CFURLGetString, CFURLRef,
    };
    use objc2_foundation::{NSArray, NSURL};

    use super::*;

    pub(crate) type OpenDocumentHandler = dyn Fn(Result<PathBuf, OpenDocumentError>) + Send + Sync;

    pub(crate) fn open_documents(urls: &NSArray<NSURL>, handler: &OpenDocumentHandler) {
        deliver(
            urls.len(),
            |i| {
                let url = urls.get(i).ok_or(OpenDocumentError::InvalidPath)?;
                document_path(url)
            },
            handler,
        );
    }

    fn document_path(url: &NSURL) -> Result<PathBuf, OpenDocumentError> {
        // SAFETY: NSURL is toll-free bridged to CFURL. All Get results are borrowed while
        // the NSArray owns the URL. Both write calls receive the actual size of the buffer.
        let url: CFURLRef = (url as *const NSURL).cast();
        let mut bytes = [0; MAX_URL_BYTES + 1];
        unsafe {
            if !CFURLGetBaseURL(url).is_null() {
                return Err(OpenDocumentError::InvalidPath);
            }
            let string = CFURLGetString(url);
            if string.is_null() {
                return Err(OpenDocumentError::InvalidPath);
            }
            if CFStringGetLength(string) > MAX_URL_BYTES as CFIndex {
                return Err(OpenDocumentError::PathTooLong);
            }
            let len = CFURLGetBytes(url, bytes.as_mut_ptr(), MAX_URL_BYTES as CFIndex);
            let raw = usize::try_from(len)
                .ok()
                .and_then(|len| bytes.get(..len))
                .ok_or(OpenDocumentError::PathTooLong)?;
            validate_url(raw)?;
            if CFURLGetFileSystemRepresentation(url, 0, bytes.as_mut_ptr(), bytes.len() as CFIndex)
                == 0
            {
                return Err(OpenDocumentError::InvalidPath);
            }
        }
        filesystem_path(&bytes)
    }

    #[cfg(test)]
    #[test]
    fn open_document_decodes_native_urls_in_order() {
        use objc2::rc::autoreleasepool;
        use objc2_foundation::NSString;
        use std::sync::{Arc, Mutex};

        autoreleasepool(|_| {
            let urls = [
                "file:///no-such-document/a%20b%23%25%E6%9C%AC",
                "https://localhost/b",
                "file://localhost/c",
                "file://server/d",
                "file:///z%00x",
            ];
            let urls = NSArray::from_vec(
                urls.into_iter()
                    .map(|s| unsafe { NSURL::URLWithString(&NSString::from_str(s)) }.unwrap())
                    .collect(),
            );
            let results = Arc::new(Mutex::new(Vec::new()));
            let inbox = results.clone();
            open_documents(&urls, &move |result| inbox.lock().unwrap().push(result));
            assert_eq!(*results.lock().unwrap(), [
                Ok(PathBuf::from("/no-such-document/a b#%本")),
                Err(OpenDocumentError::NonLocalFileUrl),
                Ok(PathBuf::from("/c")),
                Err(OpenDocumentError::NonLocalFileUrl),
                Err(OpenDocumentError::InvalidPath)
            ]);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn preserves_native_bytes_and_bounds_path_allocation() {
        use std::os::unix::ffi::OsStrExt;
        let path = filesystem_path(b"/a b/\xff\0").unwrap();
        assert_eq!(path.as_os_str().as_bytes(), b"/a b/\xff");
        assert_eq!(filesystem_path(b"/unterminated"), Err(OpenDocumentError::InvalidPath));
        for len in [MAX_PATH_BYTES, MAX_PATH_BYTES + 1] {
            let mut bytes = vec![b'x'; len];
            bytes[0] = b'/';
            bytes.push(0);
            assert_eq!(filesystem_path(&bytes).is_ok(), len == MAX_PATH_BYTES);
        }
    }

    #[test]
    fn accepts_only_absolute_local_file_urls() {
        for url in ["file:///tmp/a%20b", "FILE:/tmp/Grüße%23%3F", "file://LOCALHOST/tmp/%2500"] {
            assert_eq!(validate_url(url.as_bytes()), Ok(()), "{url}");
        }
        for url in [
            "https://localhost/tmp/a",
            "file://fileserver/tmp/a",
            "file://user@localhost/tmp/a",
            "file://localhost:80/tmp/a",
            "file://%FF/tmp/a",
        ] {
            assert_eq!(
                validate_url(url.as_bytes()),
                Err(OpenDocumentError::NonLocalFileUrl),
                "{url}"
            );
        }
        for url in [
            "file:relative",
            "file://localhost",
            "file:////server/share",
            "file:///tmp/a%00b",
            "file:///tmp/a\0b",
            "file:///tmp/a?b",
            "file:///tmp/a#b",
            "file:///tmp/%Q0",
            "file:///tmp/%",
        ] {
            assert_eq!(validate_url(url.as_bytes()), Err(OpenDocumentError::InvalidPath), "{url}");
        }
        let limit = "file:///".len();
        for size in [MAX_URL_BYTES, MAX_URL_BYTES + 1] {
            let url = format!("file:///{}", "a".repeat(size - limit));
            let expected =
                if size == MAX_URL_BYTES { Ok(()) } else { Err(OpenDocumentError::PathTooLong) };
            assert_eq!(validate_url(url.as_bytes()), expected);
        }
    }

    #[test]
    fn visits_only_the_ordered_prefix_and_reports_all_skipped_items_once() {
        for count in [0, 1, MAX_DOCUMENTS, MAX_DOCUMENTS + 1, usize::MAX] {
            let mut visited = Vec::new();
            let mut received = Vec::new();
            deliver(
                count,
                |i| {
                    visited.push(i);
                    if i == 1 {
                        Err(OpenDocumentError::InvalidPath)
                    } else {
                        Ok(i)
                    }
                },
                |result| received.push(result),
            );
            let end = count.min(MAX_DOCUMENTS);
            assert!(visited.into_iter().eq(0..end));
            let mut expected: Vec<_> = (0..end)
                .map(|i| if i == 1 { Err(OpenDocumentError::InvalidPath) } else { Ok(i) })
                .collect();
            if end < count {
                expected.push(Err(OpenDocumentError::TooManyDocuments { skipped: count - end }));
            }
            assert_eq!(received, expected);
        }
    }
}
