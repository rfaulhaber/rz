//! Decoding of files made of several compressed streams written back to back.
//!
//! gzip and bzip2 files may hold any number of independent members, and rz's
//! own gzip output has one per block.  The multi-member decoders in `flate2`
//! and `bzip2` treat every byte after a member as the start of another one, so
//! they fail on the zero padding that tape-oriented tools leave at the end.

use std::io::{self, BufRead, BufReader, Read};

/// A decoder for exactly one member, which stops at the member's last byte and
/// can hand back its reader positioned there.
pub(crate) trait MemberDecoder<R>: Read {
    fn start(reader: BufReader<R>) -> Self;
    fn into_reader(self) -> BufReader<R>;
}

impl<R: Read> MemberDecoder<R> for flate2::bufread::GzDecoder<BufReader<R>> {
    fn start(reader: BufReader<R>) -> Self {
        Self::new(reader)
    }
    fn into_reader(self) -> BufReader<R> {
        self.into_inner()
    }
}

#[cfg(feature = "bzip2")]
impl<R: Read> MemberDecoder<R> for bzip2::bufread::BzDecoder<BufReader<R>> {
    fn start(reader: BufReader<R>) -> Self {
        Self::new(reader)
    }
    fn into_reader(self) -> BufReader<R> {
        self.into_inner()
    }
}

/// Reads all members of a file as one continuous stream, ignoring zero padding
/// after a member.  Any other trailing data is an error, since it cannot be
/// told apart from a damaged member.
pub(crate) struct MemberReader<R, D> {
    /// `None` once the input is exhausted.
    decoder: Option<D>,
    _reader: std::marker::PhantomData<R>,
}

pub(crate) type GzReader<R> = MemberReader<R, flate2::bufread::GzDecoder<BufReader<R>>>;
#[cfg(feature = "bzip2")]
pub(crate) type BzReader<R> = MemberReader<R, bzip2::bufread::BzDecoder<BufReader<R>>>;

impl<R: Read, D: MemberDecoder<R>> MemberReader<R, D> {
    pub(crate) fn new(reader: R) -> Self {
        Self {
            decoder: Some(D::start(BufReader::new(reader))),
            _reader: std::marker::PhantomData,
        }
    }
}

impl<R: Read, D: MemberDecoder<R>> Read for MemberReader<R, D> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        // A zero-length read returns 0 without the member having ended.
        if buf.is_empty() {
            return Ok(0);
        }
        while let Some(decoder) = &mut self.decoder {
            let n = decoder.read(buf)?;
            if n > 0 {
                return Ok(n);
            }
            if let Some(finished) = self.decoder.take() {
                let mut reader = finished.into_reader();
                if skip_zeros(&mut reader)? {
                    self.decoder = Some(D::start(reader));
                }
            }
        }
        Ok(0)
    }
}

/// Consume zero bytes.  Returns `true` when other data follows them and
/// `false` at the end of the input.
fn skip_zeros<R: BufRead>(reader: &mut R) -> io::Result<bool> {
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return Ok(false);
        }
        match available.iter().position(|&b| b != 0) {
            Some(zeros) => {
                reader.consume(zeros);
                return Ok(true);
            }
            None => {
                let zeros = available.len();
                reader.consume(zeros);
            }
        }
    }
}
