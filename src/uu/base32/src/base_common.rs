// This file is part of the uutils coreutils package.
//
// For the full copyright and license information, please view the LICENSE
// file that was distributed with this source code.

// spell-checker:ignore hexupper lsbf msbf unpadded nopad aGVsbG8sIHdvcmxkIQ

use clap::{Arg, ArgAction, Command};
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use uucore::display::Quotable;
use uucore::encoding::{
    BASE2LSBF, BASE2MSBF, Base32Wrapper, Base58Wrapper, Base64SimdWrapper, EncodingWrapper, Format,
    SupportsFastDecodeAndEncode, Z85Wrapper,
    for_base_common::{BASE32, BASE32HEX, HEXUPPER_PERMISSIVE},
};
use uucore::error::{FromIo, UResult, USimpleError, UUsageError, strip_errno};
use uucore::format_usage;
use uucore::translate;

pub const BASE_CMD_PARSE_ERROR: i32 = 1;

/// Encoded output will be formatted in lines of this length (the last line can be shorter)
///
/// Other implementations default to 76
///
/// This default is only used if no "-w"/"--wrap" argument is passed
pub const WRAP_DEFAULT: usize = 76;

pub const BUF_SIZE: usize = 32 * 1024;

/// Largest "-w" value that is honored; anything larger turns wrapping off like GNU
const MAX_WRAP: usize = isize::MAX as usize;

pub struct Config {
    pub decode: bool,
    pub ignore_garbage: bool,
    pub wrap_cols: Option<usize>,
    pub to_read: Option<PathBuf>,
}

pub mod options {
    pub static DECODE: &str = "decode";
    pub static WRAP: &str = "wrap";
    pub static IGNORE_GARBAGE: &str = "ignore-garbage";
    pub static FILE: &str = "file";
}

impl Config {
    pub fn from(options: &clap::ArgMatches) -> UResult<Self> {
        let to_read = match options.get_many::<OsString>(options::FILE) {
            Some(mut values) => {
                let name = values.next().unwrap();

                if let Some(extra_op) = values.next() {
                    return Err(UUsageError::new(
                        BASE_CMD_PARSE_ERROR,
                        translate!("base-common-extra-operand", "operand" => extra_op.quote()),
                    ));
                }

                if name == "-" {
                    None
                } else {
                    Some(Path::new(name).to_owned())
                }
            }
            None => None,
        };

        let wrap_cols = options
            .get_one::<String>(options::WRAP)
            .map(|num| match num.parse::<usize>() {
                // A size too large to represent turns wrapping off.
                Ok(cols @ ..=MAX_WRAP) => Ok(cols),
                Ok(_) => Ok(0),
                Err(e) if *e.kind() == std::num::IntErrorKind::PosOverflow => Ok(0),
                Err(_) => Err(USimpleError::new(
                    BASE_CMD_PARSE_ERROR,
                    translate!("base-common-invalid-wrap-size", "size" => num.quote()),
                )),
            })
            .transpose()?;

        Ok(Self {
            decode: options.get_flag(options::DECODE),
            ignore_garbage: options.get_flag(options::IGNORE_GARBAGE),
            wrap_cols,
            to_read,
        })
    }
}

pub fn parse_base_cmd_args(args: impl uucore::Args, command: Command) -> UResult<Config> {
    let matches = uucore::clap_localization::handle_clap_result(command, args)?;
    Config::from(&matches)
}

pub fn base_app(about: String, usage: String) -> Command {
    let cmd = Command::new("")
        .version(uucore::crate_version!())
        .about(about)
        .override_usage(format_usage(&usage))
        .infer_long_args(true);
    uucore::clap_localization::configure_localized_command(cmd)
        // Format arguments.
        .arg(
            Arg::new(options::DECODE)
                .short('d')
                .short_alias('D') // macOS compatibility
                .long(options::DECODE)
                .help(translate!("base-common-help-decode"))
                .action(ArgAction::SetTrue)
                .overrides_with(options::DECODE),
        )
        .arg(
            Arg::new(options::IGNORE_GARBAGE)
                .short('i')
                .long(options::IGNORE_GARBAGE)
                .help(translate!("base-common-help-ignore-garbage"))
                .action(ArgAction::SetTrue)
                .overrides_with(options::IGNORE_GARBAGE),
        )
        .arg(
            Arg::new(options::WRAP)
                .short('w')
                .long(options::WRAP)
                .value_name("COLS")
                .allow_hyphen_values(true)
                .help(translate!("base-common-help-wrap", "default" => WRAP_DEFAULT))
                .overrides_with(options::WRAP),
        )
        // "multiple" arguments are used to check whether there is more than one
        // file passed in.
        .arg(
            Arg::new(options::FILE)
                .index(1)
                .action(ArgAction::Append)
                .value_parser(clap::value_parser!(OsString))
                .value_hint(clap::ValueHint::FilePath),
        )
}

pub fn get_input(config: &Config) -> UResult<Box<dyn BufRead>> {
    if let Some(path_buf) = &config.to_read {
        let file = File::open(path_buf).map_err_context(|| path_buf.maybe_quote().to_string())?;
        #[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd"))]
        let _ = rustix::fs::fadvise(&file, 0, None, rustix::fs::Advice::Sequential);
        Ok(Box::new(BufReader::with_capacity(BUF_SIZE, file)))
    } else {
        #[cfg(not(windows))]
        let stdin = uucore::io::RawReader(rustix::stdio::stdin());
        #[cfg(windows)]
        let stdin = io::stdin();
        Ok(Box::new(BufReader::with_capacity(BUF_SIZE, stdin)))
    }
}
pub fn handle_input<R: BufRead>(input: &mut R, format: Format, config: Config) -> UResult<()> {
    // Always allow padding for Base64 to avoid a full pre-scan of the input.
    let supports_fast_decode_and_encode =
        get_supports_fast_decode_and_encode(format, config.decode, true);

    let supports_fast_decode_and_encode_ref = supports_fast_decode_and_encode.as_ref();
    let mut stdout_lock = io::stdout().lock();
    let result = match (format, config.decode) {
        // Base58 must process the entire input as one big integer; keep the
        // historical behavior of buffering everything for this format only.
        (Format::Base58, _) => {
            let mut buffered = Vec::new();
            input
                .read_to_end(&mut buffered)
                .map_err(|err| USimpleError::new(1, format_read_error(&err)))?;
            if config.decode {
                fast_decode::fast_decode_buffer(
                    buffered,
                    &mut stdout_lock,
                    supports_fast_decode_and_encode_ref,
                    config.ignore_garbage,
                )
            } else {
                fast_encode::fast_encode_buffer(
                    buffered,
                    &mut stdout_lock,
                    supports_fast_decode_and_encode_ref,
                    config.wrap_cols,
                )
            }
        }
        // Streaming path for all other encodings keeps memory bounded.
        (_, true) => fast_decode::fast_decode_stream(
            input,
            &mut stdout_lock,
            supports_fast_decode_and_encode_ref,
            config.ignore_garbage,
        ),
        (_, false) => fast_encode::fast_encode_stream(
            input,
            &mut stdout_lock,
            supports_fast_decode_and_encode_ref,
            config.wrap_cols,
        ),
    };

    // Ensure any pending stdout buffer is flushed even if decoding failed; GNU basenc
    // keeps already-decoded bytes visible before reporting the error.
    match (result, stdout_lock.flush()) {
        (res, Ok(())) => res,
        (Ok(_), Err(err)) => Err(err.into()),
        (Err(original), Err(_)) => Err(original),
    }
}

pub fn get_supports_fast_decode_and_encode(
    format: Format,
    decode: bool,
    has_padding: bool,
) -> Box<dyn SupportsFastDecodeAndEncode> {
    const BASE16_VALID_DECODING_MULTIPLE: usize = 2;
    const BASE2_VALID_DECODING_MULTIPLE: usize = 8;
    const BASE32_VALID_DECODING_MULTIPLE: usize = 8;
    const BASE64_VALID_DECODING_MULTIPLE: usize = 4;

    const BASE16_UNPADDED_MULTIPLE: usize = 1;
    const BASE2_UNPADDED_MULTIPLE: usize = 1;
    const BASE32_UNPADDED_MULTIPLE: usize = 5;
    const BASE64_UNPADDED_MULTIPLE: usize = 3;

    // spell-checker:disable
    const BASE64_ALPHABET: &[u8] =
        b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789+/=";
    const BASE64URL_ALPHABET: &[u8] =
        b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789-_=";
    // spell-checker:enable

    match format {
        Format::Base16 => Box::from(EncodingWrapper::new(
            HEXUPPER_PERMISSIVE,
            BASE16_VALID_DECODING_MULTIPLE,
            BASE16_UNPADDED_MULTIPLE,
            // spell-checker:disable-next-line
            b"0123456789ABCDEFabcdef",
        )),
        Format::Base2Lsbf => Box::from(EncodingWrapper::new(
            BASE2LSBF,
            BASE2_VALID_DECODING_MULTIPLE,
            BASE2_UNPADDED_MULTIPLE,
            // spell-checker:disable-next-line
            b"01",
        )),
        Format::Base2Msbf => Box::from(EncodingWrapper::new(
            BASE2MSBF,
            BASE2_VALID_DECODING_MULTIPLE,
            BASE2_UNPADDED_MULTIPLE,
            // spell-checker:disable-next-line
            b"01",
        )),
        Format::Base32 => Box::from(Base32Wrapper::new(
            BASE32,
            BASE32_VALID_DECODING_MULTIPLE,
            BASE32_UNPADDED_MULTIPLE,
            // spell-checker:disable-next-line
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567=",
        )),
        Format::Base32Hex => Box::from(Base32Wrapper::new(
            BASE32HEX,
            BASE32_VALID_DECODING_MULTIPLE,
            BASE32_UNPADDED_MULTIPLE,
            // spell-checker:disable-next-line
            b"0123456789ABCDEFGHIJKLMNOPQRSTUV=",
        )),
        Format::Base64 | Format::Base64Url => {
            let alphabet: &'static [u8] = if matches!(format, Format::Base64Url) {
                BASE64URL_ALPHABET
            } else {
                BASE64_ALPHABET
            };
            // The alphabets end with '=', which is only valid when padding is used.
            let alphabet = if has_padding {
                alphabet
            } else {
                &alphabet[..alphabet.len() - 1]
            };
            let use_padding = !decode || has_padding;
            Box::from(Base64SimdWrapper::new(
                use_padding,
                BASE64_VALID_DECODING_MULTIPLE,
                BASE64_UNPADDED_MULTIPLE,
                alphabet,
            ))
        }
        Format::Z85 => Box::from(Z85Wrapper {}),
        Format::Base58 => Box::from(Base58Wrapper {}),
    }
}

pub mod fast_encode {
    use crate::base_common::{BUF_SIZE, WRAP_DEFAULT};
    use std::{
        io::{self, BufRead, Write},
        num::NonZeroUsize,
    };
    use uucore::{
        encoding::SupportsFastDecodeAndEncode,
        error::{UResult, USimpleError},
    };

    struct LineWrapping {
        line_length: NonZeroUsize,
        col: usize,
        print_buffer: Vec<u8>,
    }

    // Start of helper functions
    fn encode_in_chunks_to_buffer(
        supports_fast_decode_and_encode: &dyn SupportsFastDecodeAndEncode,
        read_buffer: &[u8],
        encoded_buffer: &mut Vec<u8>,
    ) -> UResult<()> {
        supports_fast_decode_and_encode.encode_to_vec(read_buffer, encoded_buffer)?;
        Ok(())
    }

    /// Flush threshold for encode buffers: batches writes to `BUF_SIZE` (32 KiB)
    /// to amortize `write` syscalls without needing an outer `BufWriter`.
    const ENCODE_FLUSH_THRESHOLD: usize = BUF_SIZE;

    fn write_without_line_breaks(
        encoded_buffer: &mut Vec<u8>,
        output: &mut dyn Write,
        is_cleanup: bool,
        empty_wrap: bool,
    ) -> io::Result<()> {
        if !encoded_buffer.is_empty()
            && (is_cleanup || encoded_buffer.len() >= ENCODE_FLUSH_THRESHOLD)
        {
            output.write_all(encoded_buffer)?;
            encoded_buffer.clear();
        }

        if is_cleanup && !empty_wrap {
            output.write_all(b"\n")?;
        }

        Ok(())
    }

    fn write_with_line_breaks(
        LineWrapping {
            line_length,
            col,
            print_buffer,
        }: &mut LineWrapping,
        encoded_buffer: &mut Vec<u8>,
        output: &mut dyn Write,
        is_cleanup: bool,
    ) -> io::Result<()> {
        let line_length = line_length.get();
        let mut remaining = encoded_buffer.as_slice();

        if !remaining.is_empty() {
            let newlines = (*col).saturating_add(remaining.len()) / line_length;
            print_buffer.reserve(remaining.len() + newlines + usize::from(is_cleanup));

            // Finish any partial line left over from the previous chunk.
            if *col > 0 {
                let take = (line_length - *col).min(remaining.len());
                print_buffer.extend_from_slice(&remaining[..take]);
                remaining = &remaining[take..];
                *col += take;
                if *col == line_length {
                    print_buffer.push(b'\n');
                    *col = 0;
                }
            }

            let mut chunks = remaining.chunks_exact(line_length);
            for line in &mut chunks {
                print_buffer.extend_from_slice(line);
                print_buffer.push(b'\n');
            }

            let tail = chunks.remainder();
            if !tail.is_empty() {
                print_buffer.extend_from_slice(tail);
                *col = tail.len();
            }

            encoded_buffer.clear();
        }

        if is_cleanup && *col > 0 {
            print_buffer.push(b'\n');
            *col = 0;
        }

        if !print_buffer.is_empty() && (is_cleanup || print_buffer.len() >= ENCODE_FLUSH_THRESHOLD)
        {
            output.write_all(print_buffer)?;
            print_buffer.clear();
        }

        Ok(())
    }

    fn write_to_output(
        line_wrapping: &mut Option<LineWrapping>,
        encoded_buffer: &mut Vec<u8>,
        output: &mut dyn Write,
        is_cleanup: bool,
        empty_wrap: bool,
    ) -> io::Result<()> {
        // Write all data in `encoded_buffer` to `output`
        if let &mut Some(ref mut li) = line_wrapping {
            write_with_line_breaks(li, encoded_buffer, output, is_cleanup)?;
        } else {
            write_without_line_breaks(encoded_buffer, output, is_cleanup, empty_wrap)?;
        }

        Ok(())
    }
    // End of helper functions

    pub fn fast_encode_buffer(
        input: Vec<u8>,
        output: &mut dyn Write,
        supports_fast_decode_and_encode: &dyn SupportsFastDecodeAndEncode,
        wrap: Option<usize>,
    ) -> UResult<()> {
        // Based on performance testing
        const ENCODE_IN_CHUNKS_OF_SIZE_MULTIPLE: usize = 1_024;

        let encode_in_chunks_of_size =
            supports_fast_decode_and_encode.unpadded_multiple() * ENCODE_IN_CHUNKS_OF_SIZE_MULTIPLE;

        assert!(encode_in_chunks_of_size > 0);

        // The "data-encoding" crate supports line wrapping, but not arbitrary line wrapping, only certain widths, so
        // line wrapping must be handled here.
        // https://github.com/ia0/data-encoding/blob/4f42ad7ef242f6d243e4de90cd1b46a57690d00e/lib/src/lib.rs#L1710
        let mut line_wrapping = match wrap {
            // Line wrapping is disabled because "-w"/"--wrap" was passed with "0"
            Some(0) => None,
            // A custom line wrapping value was passed
            Some(an) => Some(LineWrapping {
                line_length: NonZeroUsize::new(an).unwrap(),
                col: 0,
                print_buffer: Vec::<u8>::new(),
            }),
            // Line wrapping was not set, so the default is used
            None => Some(LineWrapping {
                line_length: NonZeroUsize::new(WRAP_DEFAULT).unwrap(),
                col: 0,
                print_buffer: Vec::<u8>::new(),
            }),
        };

        // Encoded data that needs to be written to `output`
        let mut encoded_buffer = Vec::<u8>::new();
        let mut chunks = input.chunks_exact(encode_in_chunks_of_size);

        for read_buffer in &mut chunks {
            encode_in_chunks_to_buffer(
                supports_fast_decode_and_encode,
                read_buffer,
                &mut encoded_buffer,
            )?;
            write_to_output(
                &mut line_wrapping,
                &mut encoded_buffer,
                output,
                false,
                wrap == Some(0),
            )?;
        }

        // Cleanup
        // `input` has finished producing data, so the data remaining in the buffers needs to be encoded and printed
        supports_fast_decode_and_encode.encode_to_vec(chunks.remainder(), &mut encoded_buffer)?;

        write_to_output(
            &mut line_wrapping,
            &mut encoded_buffer,
            output,
            true,
            wrap == Some(0),
        )?;
        Ok(())
    }

    /// Encodes all data read from `input` into Base32 using a fast, chunked
    /// implementation and writes the result to `output`.
    ///
    /// The `supports_fast_decode_and_encode` parameter supplies an optimized
    /// encoder and determines the chunk size used for bulk processing. When
    /// `wrap` is:
    /// - `Some(0)`: no line wrapping is performed,
    /// - `Some(n)`: lines are wrapped every `n` characters,
    /// - `None`: the default wrap width is applied.
    ///
    /// Remaining bytes are encoded and flushed at the end. I/O or encoding
    /// failures are propagated via `UResult`.
    pub fn fast_encode_stream(
        input: &mut dyn BufRead,
        output: &mut dyn Write,
        supports_fast_decode_and_encode: &dyn SupportsFastDecodeAndEncode,
        wrap: Option<usize>,
    ) -> UResult<()> {
        // Keep each encoded chunk small enough to stay hot in L1d cache while
        // `print_buffer` / `encoded_buffer` batches writes to `ENCODE_FLUSH_THRESHOLD`.
        const TARGET_ENCODE_CHUNK_BYTES: usize = 4 * 1024;

        let unpadded_multiple = supports_fast_decode_and_encode.unpadded_multiple();
        let encode_in_chunks_of_size = if unpadded_multiple < TARGET_ENCODE_CHUNK_BYTES {
            (TARGET_ENCODE_CHUNK_BYTES / unpadded_multiple) * unpadded_multiple
        } else {
            unpadded_multiple
        };

        assert!(encode_in_chunks_of_size > 0);

        let mut line_wrapping = match wrap {
            Some(0) => None,
            Some(an) => Some(LineWrapping {
                line_length: NonZeroUsize::new(an).unwrap(),
                col: 0,
                print_buffer: Vec::<u8>::new(),
            }),
            None => Some(LineWrapping {
                line_length: NonZeroUsize::new(WRAP_DEFAULT).unwrap(),
                col: 0,
                print_buffer: Vec::<u8>::new(),
            }),
        };

        // Buffers
        let mut encoded_buffer = Vec::<u8>::new();
        let mut leftover_buffer = Vec::<u8>::with_capacity(encode_in_chunks_of_size.min(BUF_SIZE));

        while let read_buffer = input
            .fill_buf()
            .map_err(|e| USimpleError::new(1, super::format_read_error(&e)))?
            && !read_buffer.is_empty()
        {
            let mut consumed = 0;

            if !leftover_buffer.is_empty() {
                let needed = encode_in_chunks_of_size - leftover_buffer.len();
                let take = needed.min(read_buffer.len());
                leftover_buffer.extend_from_slice(&read_buffer[..take]);
                consumed += take;

                if leftover_buffer.len() == encode_in_chunks_of_size {
                    encode_in_chunks_to_buffer(
                        supports_fast_decode_and_encode,
                        leftover_buffer.as_slice(),
                        &mut encoded_buffer,
                    )?;
                    leftover_buffer.clear();

                    write_to_output(
                        &mut line_wrapping,
                        &mut encoded_buffer,
                        output,
                        false,
                        wrap == Some(0),
                    )?;
                }
            }

            let remaining = &read_buffer[consumed..];
            let full_chunk_bytes =
                (remaining.len() / encode_in_chunks_of_size) * encode_in_chunks_of_size;

            if full_chunk_bytes > 0 {
                for chunk in remaining[..full_chunk_bytes].chunks_exact(encode_in_chunks_of_size) {
                    encode_in_chunks_to_buffer(
                        supports_fast_decode_and_encode,
                        chunk,
                        &mut encoded_buffer,
                    )?;
                    write_to_output(
                        &mut line_wrapping,
                        &mut encoded_buffer,
                        output,
                        false,
                        wrap == Some(0),
                    )?;
                }
                consumed += full_chunk_bytes;
            }

            if consumed < read_buffer.len() {
                leftover_buffer.extend_from_slice(&read_buffer[consumed..]);
                consumed = read_buffer.len();
            }

            input.consume(consumed);

            // `leftover_buffer` should never exceed one partial chunk.
            debug_assert!(leftover_buffer.len() < encode_in_chunks_of_size);
        }

        // Encode any remaining bytes and flush
        supports_fast_decode_and_encode.encode_to_vec(&leftover_buffer, &mut encoded_buffer)?;

        write_to_output(
            &mut line_wrapping,
            &mut encoded_buffer,
            output,
            true,
            wrap == Some(0),
        )?;

        Ok(())
    }
}

pub mod fast_decode {
    use crate::base_common::BUF_SIZE;
    use std::io::{self, BufRead, Write};
    use uucore::{
        encoding::SupportsFastDecodeAndEncode,
        error::{UResult, USimpleError},
        translate,
    };

    // Start of helper functions
    fn alphabet_lookup(alphabet: &[u8]) -> [bool; 256] {
        // Precompute O(1) membership checks so we can validate bytes during error recovery
        // or `--ignore-garbage` filtering.
        let mut table = [false; 256];

        for &byte in alphabet {
            table[usize::from(byte)] = true;
        }
        table[usize::from(b'\n')] = false;
        table[usize::from(b'\r')] = false;

        table
    }

    fn decode_in_chunks_to_buffer(
        supports_fast_decode_and_encode: &dyn SupportsFastDecodeAndEncode,
        read_buffer_filtered: &[u8],
        decoded_buffer: &mut Vec<u8>,
    ) -> UResult<()> {
        supports_fast_decode_and_encode.decode_into_vec(read_buffer_filtered, decoded_buffer)?;
        Ok(())
    }

    fn write_to_output(decoded_buffer: &mut Vec<u8>, output: &mut dyn Write) -> io::Result<()> {
        // Write all data in `decoded_buffer` to `output`
        if !decoded_buffer.is_empty() {
            output.write_all(decoded_buffer.as_slice())?;
            decoded_buffer.clear();
        }

        Ok(())
    }

    fn flush_decoded_buffer(
        decoded_buffer: &mut Vec<u8>,
        output: &mut dyn Write,
        force: bool,
    ) -> io::Result<()> {
        if !decoded_buffer.is_empty() && (force || decoded_buffer.len() >= BUF_SIZE) {
            output.write_all(decoded_buffer.as_slice())?;
            decoded_buffer.clear();
        }
        Ok(())
    }

    fn flush_ready_chunks(
        buffer: &mut Vec<u8>,
        block_limit: usize,
        valid_multiple: usize,
        supports_fast_decode_and_encode: &dyn SupportsFastDecodeAndEncode,
        decoded_buffer: &mut Vec<u8>,
        output: &mut dyn Write,
    ) -> UResult<()> {
        // While at least one full decode block is buffered, keep draining
        // it and never yield more than block_limit per chunk.
        while buffer.len() >= valid_multiple {
            let take = buffer.len().min(block_limit);
            let aligned_take = take - (take % valid_multiple);

            if aligned_take < valid_multiple {
                break;
            }

            decode_in_chunks_to_buffer(
                supports_fast_decode_and_encode,
                &buffer[..aligned_take],
                decoded_buffer,
            )?;

            write_to_output(decoded_buffer, output)?;

            buffer.drain(..aligned_take);
        }

        Ok(())
    }

    struct StreamDecodeContext<'a> {
        alphabet_table: [bool; 256],
        valid_multiple: usize,
        chunk_size: usize,
        supports_partial_decode: bool,
        decoder: &'a dyn SupportsFastDecodeAndEncode,
    }

    impl StreamDecodeContext<'_> {
        /// Cold-path fallback when a bulk chunk fails to decode for an encoding that
        /// supports partial block output (Base32 / `Base32Hex`). Decodes valid prefix
        /// blocks one quantum at a time so output before an error matches byte-by-byte
        /// decoding, and also handles concatenated padded blocks.
        fn decode_partial_blocks_on_error(
            &self,
            chunk: &[u8],
            decoded_buffer: &mut Vec<u8>,
            output: &mut dyn Write,
        ) -> UResult<()> {
            let valid_prefix_len = chunk
                .iter()
                .position(|&b| !self.alphabet_table[usize::from(b)])
                .unwrap_or(chunk.len());
            let aligned_len = valid_prefix_len - (valid_prefix_len % self.valid_multiple);

            for block in chunk[..aligned_len].chunks_exact(self.valid_multiple) {
                let saved = decoded_buffer.len();
                if let Err(err) = self.decoder.decode_into_vec(block, decoded_buffer) {
                    decoded_buffer.truncate(saved);
                    flush_decoded_buffer(decoded_buffer, output, true)?;
                    return Err(err);
                }
            }

            if valid_prefix_len < chunk.len() {
                flush_decoded_buffer(decoded_buffer, output, true)?;
                return Err(USimpleError::new(
                    1,
                    translate!("base-common-invalid-input"),
                ));
            }

            flush_decoded_buffer(decoded_buffer, output, false)?;
            Ok(())
        }

        fn decode_chunk(
            &self,
            chunk: &[u8],
            decoded_buffer: &mut Vec<u8>,
            output: &mut dyn Write,
        ) -> UResult<()> {
            let saved = decoded_buffer.len();
            match self.decoder.decode_into_vec(chunk, decoded_buffer) {
                Ok(()) => {
                    flush_decoded_buffer(decoded_buffer, output, false)?;
                    Ok(())
                }
                Err(err) => {
                    decoded_buffer.truncate(saved);
                    if self.supports_partial_decode {
                        self.decode_partial_blocks_on_error(chunk, decoded_buffer, output)
                    } else {
                        flush_decoded_buffer(decoded_buffer, output, true)?;
                        Err(err)
                    }
                }
            }
        }

        fn process_strict_buffer(
            &self,
            mut remaining: &[u8],
            buf: &mut [u8],
            buf_len: &mut usize,
            decoded_buffer: &mut Vec<u8>,
            output: &mut dyn Write,
        ) -> UResult<()> {
            while !remaining.is_empty() {
                let (mut segment, next_start) = match memchr::memchr2(b'\n', b'\r', remaining) {
                    Some(pos) => (&remaining[..pos], pos + 1),
                    None => (remaining, remaining.len()),
                };

                // Zero-copy fast path for unwrapped or long lines.
                while *buf_len == 0 && segment.len() >= self.chunk_size {
                    self.decode_chunk(&segment[..self.chunk_size], decoded_buffer, output)?;
                    segment = &segment[self.chunk_size..];
                }

                while !segment.is_empty() {
                    let take = segment.len().min(self.chunk_size - *buf_len);
                    buf[*buf_len..*buf_len + take].copy_from_slice(&segment[..take]);
                    *buf_len += take;
                    segment = &segment[take..];

                    if *buf_len == self.chunk_size {
                        self.decode_chunk(&buf[..self.chunk_size], decoded_buffer, output)?;
                        *buf_len = 0;
                    }
                }

                remaining = &remaining[next_start..];
            }

            Ok(())
        }

        fn process_ignore_garbage_buffer(
            &self,
            mut remaining: &[u8],
            buf: &mut [u8],
            buf_len: &mut usize,
            decoded_buffer: &mut Vec<u8>,
            output: &mut dyn Write,
        ) -> UResult<()> {
            while !remaining.is_empty() {
                let take = remaining.len().min(self.chunk_size - *buf_len);
                let dst = &mut buf[*buf_len..*buf_len + take];
                let mut written = 0;
                for &byte in &remaining[..take] {
                    // `written` increases by at most 1 per iteration, so `written < take == dst.len()`.
                    dst[written] = byte;
                    written += usize::from(self.alphabet_table[usize::from(byte)]);
                }
                *buf_len += written;
                remaining = &remaining[take..];

                if *buf_len == self.chunk_size {
                    self.decode_chunk(&buf[..self.chunk_size], decoded_buffer, output)?;
                    *buf_len = 0;
                }
            }

            Ok(())
        }
    }
    // End of helper functions

    pub fn fast_decode_buffer(
        input: Vec<u8>,
        output: &mut dyn Write,
        supports_fast_decode_and_encode: &dyn SupportsFastDecodeAndEncode,
        ignore_garbage: bool,
    ) -> UResult<()> {
        const DECODE_IN_CHUNKS_OF_SIZE_MULTIPLE: usize = 1_024;

        let alphabet = supports_fast_decode_and_encode.alphabet();
        let alphabet_table = alphabet_lookup(alphabet);
        let valid_multiple = supports_fast_decode_and_encode.valid_decoding_multiple();
        let decode_in_chunks_of_size = valid_multiple * DECODE_IN_CHUNKS_OF_SIZE_MULTIPLE;

        assert!(decode_in_chunks_of_size > 0);
        assert!(valid_multiple > 0);

        // Start of buffers

        // Decoded data that needs to be written to `output`
        let mut decoded_buffer = Vec::<u8>::new();

        // End of buffers

        let mut buffer = Vec::with_capacity(decode_in_chunks_of_size);

        let supports_partial_decode = supports_fast_decode_and_encode.supports_partial_decode();

        for &byte in &input {
            if byte == b'\n' || byte == b'\r' {
                continue;
            }

            if alphabet_table[usize::from(byte)] {
                buffer.push(byte);
            } else if ignore_garbage {
                continue;
            } else {
                return Err(USimpleError::new(
                    1,
                    translate!("base-common-invalid-input"),
                ));
            }

            // Encodings without partial decode (base58) are one big number, so
            // they are decoded in one go after the loop, never in chunks.
            if supports_partial_decode {
                flush_ready_chunks(
                    &mut buffer,
                    decode_in_chunks_of_size,
                    valid_multiple,
                    supports_fast_decode_and_encode,
                    &mut decoded_buffer,
                    output,
                )?;
            }
        }

        if supports_partial_decode {
            flush_ready_chunks(
                &mut buffer,
                decode_in_chunks_of_size,
                valid_multiple,
                supports_fast_decode_and_encode,
                &mut decoded_buffer,
                output,
            )?;
        }

        if !buffer.is_empty() {
            let mut owned_chunk: Option<Vec<u8>> = None;
            let mut had_invalid_tail = false;

            if let Some(pad_result) = supports_fast_decode_and_encode.pad_remainder(&buffer) {
                had_invalid_tail = pad_result.had_invalid_tail;
                owned_chunk = Some(pad_result.chunk);
            }

            let final_chunk = owned_chunk.as_deref().unwrap_or(&buffer);

            supports_fast_decode_and_encode.decode_into_vec(final_chunk, &mut decoded_buffer)?;
            write_to_output(&mut decoded_buffer, output)?;

            if had_invalid_tail {
                return Err(USimpleError::new(
                    1,
                    translate!("base-common-invalid-input"),
                ));
            }
        }

        Ok(())
    }

    pub fn fast_decode_stream(
        input: &mut dyn BufRead,
        output: &mut dyn Write,
        supports_fast_decode_and_encode: &dyn SupportsFastDecodeAndEncode,
        ignore_garbage: bool,
    ) -> UResult<()> {
        const DECODE_IN_CHUNKS_OF_SIZE_MULTIPLE: usize = 1_024;

        let valid_multiple = supports_fast_decode_and_encode.valid_decoding_multiple();
        let decode_in_chunks_of_size = valid_multiple * DECODE_IN_CHUNKS_OF_SIZE_MULTIPLE;

        assert!(decode_in_chunks_of_size > 0);
        assert!(valid_multiple > 0);

        let ctx = StreamDecodeContext {
            alphabet_table: alphabet_lookup(supports_fast_decode_and_encode.alphabet()),
            valid_multiple,
            chunk_size: decode_in_chunks_of_size,
            supports_partial_decode: supports_fast_decode_and_encode.supports_partial_decode(),
            decoder: supports_fast_decode_and_encode,
        };

        let mut buf = vec![0u8; decode_in_chunks_of_size];
        let mut buf_len = 0usize;
        let mut decoded_buffer = Vec::<u8>::with_capacity(BUF_SIZE);

        while let read_buffer = input
            .fill_buf()
            .map_err(|e| USimpleError::new(1, super::format_read_error(&e)))?
            && let read_len @ 1.. = read_buffer.len()
        {
            if ignore_garbage {
                ctx.process_ignore_garbage_buffer(
                    read_buffer,
                    &mut buf,
                    &mut buf_len,
                    &mut decoded_buffer,
                    output,
                )?;
            } else {
                ctx.process_strict_buffer(
                    read_buffer,
                    &mut buf,
                    &mut buf_len,
                    &mut decoded_buffer,
                    output,
                )?;
            }

            input.consume(read_len);
        }

        if ctx.supports_partial_decode {
            let aligned = buf_len - (buf_len % valid_multiple);
            if aligned > 0 {
                ctx.decode_chunk(&buf[..aligned], &mut decoded_buffer, output)?;
                buf.copy_within(aligned..buf_len, 0);
                buf_len -= aligned;
            }
        }

        if buf_len > 0 {
            let remainder = &buf[..buf_len];
            // Validate every byte in the trailing remainder before `pad_remainder`
            // can trim invalid-length tails.
            if !ignore_garbage
                && remainder
                    .iter()
                    .any(|&b| !ctx.alphabet_table[usize::from(b)])
            {
                flush_decoded_buffer(&mut decoded_buffer, output, true)?;
                return Err(USimpleError::new(
                    1,
                    translate!("base-common-invalid-input"),
                ));
            }

            let mut owned_chunk: Option<Vec<u8>> = None;
            let mut had_invalid_tail = false;

            if let Some(pad_result) = supports_fast_decode_and_encode.pad_remainder(remainder) {
                had_invalid_tail = pad_result.had_invalid_tail;
                owned_chunk = Some(pad_result.chunk);
            }

            let final_chunk = owned_chunk.as_deref().unwrap_or(remainder);

            let saved = decoded_buffer.len();
            if let Err(err) =
                supports_fast_decode_and_encode.decode_into_vec(final_chunk, &mut decoded_buffer)
            {
                decoded_buffer.truncate(saved);
                flush_decoded_buffer(&mut decoded_buffer, output, true)?;
                return Err(err);
            }
            flush_decoded_buffer(&mut decoded_buffer, output, true)?;

            if had_invalid_tail {
                return Err(USimpleError::new(
                    1,
                    translate!("base-common-invalid-input"),
                ));
            }
        } else {
            flush_decoded_buffer(&mut decoded_buffer, output, true)?;
        }

        Ok(())
    }
}

fn format_read_error(error: &io::Error) -> String {
    translate!("base-common-read-error", "error" => strip_errno(error))
}

/// Determines if the input buffer contains any padding ('=') ignoring trailing whitespace.
#[cfg(test)]
fn read_and_has_padding<R: io::Read>(input: &mut R) -> UResult<(bool, Vec<u8>)> {
    let mut buf = Vec::new();
    input
        .read_to_end(&mut buf)
        .map_err(|err| USimpleError::new(1, format_read_error(&err)))?;

    // Treat the stream as padded if any '=' exists (GNU coreutils continues decoding
    // even when padding bytes are followed by more data).
    let has_padding = buf.contains(&b'=');

    Ok((has_padding, buf))
}

#[cfg(test)]
mod tests {
    use crate::base_common::{
        fast_decode::fast_decode_stream, fast_encode::fast_encode_stream,
        get_supports_fast_decode_and_encode, read_and_has_padding,
    };
    use std::io::Cursor;
    use uucore::encoding::Format;

    fn sample_bytes(len: usize) -> Vec<u8> {
        (0..len).map(|i| ((i * 131 + 17) & 0xFF) as u8).collect()
    }

    #[test]
    fn test_has_padding() {
        let test_cases = vec![
            ("aGVsbG8sIHdvcmxkIQ==", true),
            ("aGVsbG8sIHdvcmxkIQ== ", true),
            ("aGVsbG8sIHdvcmxkIQ==\n", true),
            ("aGVsbG8sIHdvcmxkIQ== \n", true),
            ("aGVsbG8sIHdvcmxkIQ=", true),
            ("aGVsbG8sIHdvcmxkIQ= ", true),
            ("MTIzNA==MTIzNA", true),
            ("MTIzNA==\nMTIzNA", true),
            ("aGVsbG8sIHdvcmxkIQ \n", false),
            ("aGVsbG8sIHdvcmxkIQ", false),
        ];

        for (input, expected) in test_cases {
            let mut cursor = Cursor::new(input.as_bytes());
            assert_eq!(
                read_and_has_padding(&mut cursor).unwrap().0,
                expected,
                "Failed for input: '{input}'"
            );
        }
    }

    #[test]
    fn test_stream_encode_decode_round_trip_widths_and_formats() {
        let formats = [
            Format::Base64,
            Format::Base64Url,
            Format::Base32,
            Format::Base32Hex,
            Format::Base16,
            Format::Base2Msbf,
            Format::Base2Lsbf,
            Format::Z85,
        ];
        // Multiple of 4 so Z85 encodes cleanly; large enough to span multiple 4 KiB / 32 KiB buffers.
        let raw = sample_bytes(20_000);

        for fmt in formats {
            let encoder = get_supports_fast_decode_and_encode(fmt, false, true);
            let decoder = get_supports_fast_decode_and_encode(fmt, true, true);

            let mut unwrapped = Vec::new();
            fast_encode_stream(
                &mut Cursor::new(&raw),
                &mut unwrapped,
                encoder.as_ref(),
                Some(0),
            )
            .unwrap();
            assert!(!unwrapped.contains(&b'\n'));

            // Zero-copy unwrapped decode path (> chunk_size continuous run).
            let mut decoded_w0 = Vec::new();
            fast_decode_stream(
                &mut Cursor::new(&unwrapped),
                &mut decoded_w0,
                decoder.as_ref(),
                false,
            )
            .unwrap();
            assert_eq!(decoded_w0, raw);

            for wrap in [None, Some(1), Some(17), Some(76), Some(100_000)] {
                let width = wrap.unwrap_or(super::WRAP_DEFAULT);
                let mut wrapped = Vec::new();
                fast_encode_stream(&mut Cursor::new(&raw), &mut wrapped, encoder.as_ref(), wrap)
                    .unwrap();

                // Verify exact line wrapping against the unwrapped output.
                let mut expected =
                    Vec::with_capacity(unwrapped.len() + unwrapped.len() / width + 1);
                for chunk in unwrapped.chunks(width) {
                    expected.extend_from_slice(chunk);
                    expected.push(b'\n');
                }
                assert_eq!(wrapped, expected, "wrap mismatch for {fmt:?} wrap={wrap:?}");

                // Decode with LF and with CRLF line endings.
                let mut decoded = Vec::new();
                fast_decode_stream(
                    &mut Cursor::new(&wrapped),
                    &mut decoded,
                    decoder.as_ref(),
                    false,
                )
                .unwrap();
                assert_eq!(decoded, raw);

                let crlf: Vec<u8> = wrapped
                    .iter()
                    .flat_map(|&b| {
                        if b == b'\n' {
                            vec![b'\r', b'\n']
                        } else {
                            vec![b]
                        }
                    })
                    .collect();
                decoded.clear();
                fast_decode_stream(
                    &mut Cursor::new(&crlf),
                    &mut decoded,
                    decoder.as_ref(),
                    false,
                )
                .unwrap();
                assert_eq!(decoded, raw);
            }
        }
    }

    #[test]
    fn test_stream_encode_empty_and_exact_multiple_wrap() {
        let encoder = get_supports_fast_decode_and_encode(Format::Base64, false, true);

        // Empty input emits nothing, even with wrapping enabled.
        for wrap in [None, Some(0), Some(10)] {
            let mut out = Vec::new();
            fast_encode_stream(&mut Cursor::new(b""), &mut out, encoder.as_ref(), wrap).unwrap();
            assert!(out.is_empty());
        }

        // 15 bytes -> 20 base64 chars; wrap=10 is an exact multiple and must not double-terminate.
        let mut out = Vec::new();
        fast_encode_stream(
            &mut Cursor::new(b"0123456789abcde"),
            &mut out,
            encoder.as_ref(),
            Some(10),
        )
        .unwrap();
        // spell-checker:disable-next-line
        assert_eq!(out, b"MDEyMzQ1Nj\nc4OWFiY2Rl\n");

        // Multi-chunk exact multiple: chunk 1 emits 5460 chars (5460 % 8 == 4), and chunk 2
        // emits 4 chars to finish the line with an empty remainder. `col` must reset to 0 so
        // cleanup does not append a second trailing newline.
        let multi = vec![b'A'; 4098];
        out.clear();
        fast_encode_stream(
            &mut Cursor::new(&multi),
            &mut out,
            encoder.as_ref(),
            Some(8),
        )
        .unwrap();
        assert_eq!(out.len(), 5464 + 5464 / 8);
        assert!(out.ends_with(b"\n") && !out.ends_with(b"\n\n"));
    }

    #[test]
    fn test_stream_decode_chunk_error_and_partial_prefix() {
        // Non-partial (Base64): chunk 1 (4096 bytes -> 3072 decoded) is flushed when chunk 2 fails.
        let b64_dec = get_supports_fast_decode_and_encode(Format::Base64, true, true);
        let mut b64_in = vec![b'A'; 4096];
        b64_in.extend_from_slice(b"AAAA!");
        let mut out = Vec::new();
        assert!(
            fast_decode_stream(&mut Cursor::new(&b64_in), &mut out, b64_dec.as_ref(), false)
                .is_err()
        );
        assert_eq!(out.len(), 3072);

        // Non-partial (Base16): chunk 1 (2048 bytes -> 1024 decoded) is flushed, invalid chunk 2 is truncated.
        let b16_dec = get_supports_fast_decode_and_encode(Format::Base16, true, true);
        let mut b16_in = vec![b'A'; 2048];
        b16_in.extend_from_slice(b"4142ZZ");
        out.clear();
        assert!(
            fast_decode_stream(&mut Cursor::new(&b16_in), &mut out, b16_dec.as_ref(), false)
                .is_err()
        );
        assert_eq!(out.len(), 1024);

        // Partial (Base32): error mid-way through chunk 2 preserves exact 8-byte block prefix.
        let b32_dec = get_supports_fast_decode_and_encode(Format::Base32, true, true);
        // spell-checker:disable-next-line
        let mut b32_in = b"MFRGGZDF".repeat(1027);
        b32_in.push(b'!');
        // spell-checker:disable-next-line
        b32_in.extend_from_slice(b"MFRGGZDF");
        out.clear();
        assert!(
            fast_decode_stream(&mut Cursor::new(&b32_in), &mut out, b32_dec.as_ref(), false)
                .is_err()
        );
        assert_eq!(out, b"abcde".repeat(1027));

        // Partial (Base32): bad padding in block 2 keeps block 1 output.
        out.clear();
        // spell-checker:disable-next-line
        let bad_pad = b"MFRGG===MFR=====";
        assert!(
            fast_decode_stream(&mut Cursor::new(bad_pad), &mut out, b32_dec.as_ref(), false)
                .is_err()
        );
        assert_eq!(out, b"abc");

        // Partial (Base32): concatenated padded blocks across > 8 KiB chunk boundary + unpadded tail.
        // spell-checker:disable-next-line
        let mut concat = b"MFRGG===".repeat(1200);
        // spell-checker:disable-next-line
        concat.extend_from_slice(b"MFRGG");
        out.clear();
        fast_decode_stream(&mut Cursor::new(&concat), &mut out, b32_dec.as_ref(), false).unwrap();
        assert_eq!(out, b"abc".repeat(1201));

        // Partial (Base32Hex): non-alphabet byte in EOF remainder must fail before `pad_remainder` trims it.
        let b32hex_dec = get_supports_fast_decode_and_encode(Format::Base32Hex, true, true);
        out.clear();
        // spell-checker:disable-next-line
        assert!(
            fast_decode_stream(
                &mut Cursor::new(b"CPNMU\0"),
                &mut out,
                b32hex_dec.as_ref(),
                false
            )
            .is_err()
        );
        assert!(out.is_empty());
    }

    #[test]
    fn test_stream_decode_ignore_garbage_multi_chunk() {
        let raw = sample_bytes(16_384);
        for fmt in [Format::Base64, Format::Base32, Format::Base16] {
            let encoder = get_supports_fast_decode_and_encode(fmt, false, true);
            let decoder = get_supports_fast_decode_and_encode(fmt, true, true);
            let mut encoded = Vec::new();
            fast_encode_stream(
                &mut Cursor::new(&raw),
                &mut encoded,
                encoder.as_ref(),
                Some(76),
            )
            .unwrap();

            // Inject NUL, high bytes, CR, LF, and punctuation throughout the stream.
            let mut noisy = Vec::with_capacity(encoded.len() * 2);
            for (idx, &b) in encoded.iter().enumerate() {
                if idx % 13 == 0 {
                    noisy.extend_from_slice(&[0x00, b'!', 0xFF, b'\r']);
                }
                noisy.push(b);
            }

            let mut decoded = Vec::new();
            fast_decode_stream(
                &mut Cursor::new(&noisy),
                &mut decoded,
                decoder.as_ref(),
                true,
            )
            .unwrap();
            assert_eq!(decoded, raw);
        }
    }
}
