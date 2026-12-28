//! The compression layer around a tar stream, used both to create archives and
//! to rewrite them.

use std::io::{self, BufWriter, Write};
use std::sync::Arc;

use camino::Utf8PathBuf;

use crate::error::Result;
use crate::parallel::OrderedJobs;
use crate::{CompressOpts, filter};

/// A compressor that tar data is written to.
pub(crate) trait TarEncoder<W>: Write {
    /// Write what is still missing from the compressed stream and return the
    /// underlying writer, which is not flushed.
    fn finish(self: Box<Self>) -> io::Result<W>;
}

/// Write `inputs` as a tar archive through `encoder`.
pub(crate) fn write_archive<'a, W: Write + 'a>(
    inputs: &[Utf8PathBuf],
    encoder: Box<dyn TarEncoder<BufWriter<W>> + 'a>,
    opts: &CompressOpts<'_>,
) -> Result<()> {
    let mut builder = tar::Builder::new(encoder);
    builder.follow_symlinks(opts.follow_symlinks);
    filter::append_inputs(&mut builder, inputs, opts)?;

    let buf = builder.into_inner()?.finish()?;
    let mut writer = buf.into_inner().map_err(io::Error::from)?;
    writer.flush()?;
    Ok(())
}

/// How much data [`BlockWriter`] compresses at a time.
///
/// Archives must not depend on the number of threads, so this is a constant.
pub(crate) const BLOCK_SIZE: usize = 1024 * 1024;

type CompressBlock = dyn Fn(&[u8]) -> io::Result<Vec<u8>> + Send + Sync;

/// Compresses blocks of the data in parallel, each into a stream of its own.
///
/// For formats in which concatenated streams are a valid stream.  Two blocks for
/// each thread are in memory at most.
pub(crate) struct BlockWriter<W> {
    inner: W,
    block: Vec<u8>,
    compress: Arc<CompressBlock>,
    jobs: OrderedJobs<io::Result<Vec<u8>>>,
}

impl<W: Write> BlockWriter<W> {
    pub(crate) fn new(
        inner: W,
        compress: impl Fn(&[u8]) -> io::Result<Vec<u8>> + Send + Sync + 'static,
    ) -> Self {
        let threads = rayon::current_num_threads() as u64;
        Self {
            inner,
            block: Vec::new(),
            compress: Arc::new(compress),
            jobs: OrderedJobs::new(threads * 2),
        }
    }

    fn start_block(&mut self) -> io::Result<()> {
        while !self.jobs.has_room(1) {
            self.write_next()?;
        }
        let block = std::mem::replace(&mut self.block, Vec::with_capacity(BLOCK_SIZE));
        let compress = Arc::clone(&self.compress);
        self.jobs.start(1, move || compress(&block));
        Ok(())
    }

    /// Write the result of the oldest job.  Returns whether there was one.
    fn write_next(&mut self) -> io::Result<bool> {
        let Some(compressed) = self.jobs.next()? else {
            return Ok(false);
        };
        self.inner.write_all(&compressed?)?;
        Ok(true)
    }
}

impl<W: Write> Write for BlockWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        // A full block waits here until more data comes, so that `finish` knows
        // whether it is the only one.
        if self.block.len() == BLOCK_SIZE && !buf.is_empty() {
            self.start_block()?;
        }
        let n = buf.len().min(BLOCK_SIZE - self.block.len());
        self.block.extend_from_slice(&buf[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        if !self.block.is_empty() {
            self.start_block()?;
        }
        while self.write_next()? {}
        self.inner.flush()
    }
}

impl<W: Write> TarEncoder<W> for BlockWriter<W> {
    fn finish(mut self: Box<Self>) -> io::Result<W> {
        if self.jobs.is_empty() {
            // Small archives are not worth starting the thread pool.
            let compressed = (self.compress)(&self.block)?;
            self.inner.write_all(&compressed)?;
        } else {
            self.start_block()?;
            while self.write_next()? {}
        }
        Ok(self.inner)
    }
}

#[cfg(test)]
mod tests {
    use std::io::{self, Write};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::{BLOCK_SIZE, BlockWriter, TarEncoder};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    /// Stands in for a full disk or a closed pipe.
    struct FailingWriter;

    impl Write for FailingWriter {
        fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
            Err(io::ErrorKind::BrokenPipe.into())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn copy(block: &[u8]) -> io::Result<Vec<u8>> {
        Ok(block.to_vec())
    }

    #[test]
    fn blocks_are_written_in_order() -> TestResult {
        for len in [0, 1, BLOCK_SIZE, BLOCK_SIZE + 1, 5 * BLOCK_SIZE + 7] {
            let data: Vec<u8> = (0..len).map(|i| (i / 1000 % 251) as u8).collect();
            let mut writer = Box::new(BlockWriter::new(Vec::new(), copy));
            writer.write_all(&data)?;
            assert!(writer.finish()? == data, "{len} bytes came back changed");
        }
        Ok(())
    }

    #[test]
    fn data_is_split_at_the_block_size() -> TestResult {
        let sizes = |block: &[u8]| Ok(format!("{} ", block.len()).into_bytes());
        for (len, expected) in [
            (0, "0 "),
            (BLOCK_SIZE, "1048576 "),
            (2 * BLOCK_SIZE + 3, "1048576 1048576 3 "),
        ] {
            let mut writer = Box::new(BlockWriter::new(Vec::new(), sizes));
            writer.write_all(&vec![0; len])?;
            assert_eq!(String::from_utf8(writer.finish()?)?, expected);
        }
        Ok(())
    }

    #[test]
    fn unwritten_blocks_are_limited() -> TestResult {
        struct Counting(Arc<AtomicUsize>);
        impl Write for Counting {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.0.fetch_add(buf.len(), Ordering::SeqCst);
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let written = Arc::new(AtomicUsize::new(0));
        let mut writer = BlockWriter::new(Counting(Arc::clone(&written)), copy);
        let limit = rayon::current_num_threads() * 2;
        let block = vec![0; BLOCK_SIZE];
        for i in 1..=limit * 2 {
            writer.write_all(&block)?;
            // One more is being filled.
            let unwritten = i - written.load(Ordering::SeqCst) / BLOCK_SIZE;
            assert!(unwritten <= limit + 1, "{unwritten} blocks are in memory");
        }
        Ok(())
    }

    #[test]
    fn errors_of_the_writer_and_the_compressor_are_returned() {
        for len in [1, 3 * BLOCK_SIZE] {
            let mut writer = Box::new(BlockWriter::new(FailingWriter, copy));
            let result = writer.write_all(&vec![0; len]).and_then(|()| writer.finish());
            assert!(result.is_err(), "{len} bytes: the write error was lost");

            let fail = |_: &[u8]| Err(io::Error::other("no luck"));
            let mut writer = Box::new(BlockWriter::new(Vec::new(), fail));
            let result = writer.write_all(&vec![0; len]).and_then(|()| writer.finish());
            assert!(result.is_err(), "{len} bytes: the compressor's error was lost");
        }
    }
}
