use std::io;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("not found: {0}")]
    NotFound(String),
    #[error("not a directory: {0}")]
    NotADirectory(String),
    #[error("is a directory: {0}")]
    IsADirectory(String),
    #[error("unsupported: {0}")]
    Unsupported(String),
    #[error("authentication required: {0}")]
    Auth(String),
    #[error("remote error: {0}")]
    Remote(String),
    #[error("archive error: {0}")]
    Archive(String),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    pub fn remote(msg: impl std::fmt::Display) -> Self {
        Error::Remote(msg.to_string())
    }
    pub fn archive(msg: impl std::fmt::Display) -> Self {
        Error::Archive(msg.to_string())
    }
}

impl From<Error> for io::Error {
    fn from(e: Error) -> Self {
        match e {
            Error::Io(e) => e,
            Error::NotFound(m) => io::Error::new(io::ErrorKind::NotFound, m),
            Error::Unsupported(m) => io::Error::new(io::ErrorKind::Unsupported, m),
            other => io::Error::other(other.to_string()),
        }
    }
}

impl From<reqwest::Error> for Error {
    fn from(e: reqwest::Error) -> Self {
        Error::Remote(e.to_string())
    }
}

impl From<zip::result::ZipError> for Error {
    fn from(e: zip::result::ZipError) -> Self {
        Error::Archive(format!("zip: {e}"))
    }
}

impl From<sevenz_rust2::Error> for Error {
    fn from(e: sevenz_rust2::Error) -> Self {
        Error::Archive(format!("7z: {e}"))
    }
}
