//! The state tables of the default parser, made from
//! src/backend/tsearch/wparser_def.c (PostgreSQL 19.0).
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use super::parser::{Action, Test, Test::*, Special};

/// tok_alias and lex_descr
pub const TOKENS: [(&str, &str); 23] = [
    ("asciiword", "Word, all ASCII"),
    ("word", "Word, all letters"),
    ("numword", "Word, letters and digits"),
    ("email", "Email address"),
    ("url", "URL"),
    ("host", "Host"),
    ("sfloat", "Scientific notation"),
    ("version", "Version number"),
    ("hword_numpart", "Hyphenated word part, letters and digits"),
    ("hword_part", "Hyphenated word part, all letters"),
    ("hword_asciipart", "Hyphenated word part, all ASCII"),
    ("blank", "Space symbols"),
    ("tag", "XML tag"),
    ("protocol", "Protocol head"),
    ("numhword", "Hyphenated word, letters and digits"),
    ("asciihword", "Hyphenated word, all ASCII"),
    ("hword", "Hyphenated word, all letters"),
    ("url_path", "URL path"),
    ("file", "File or path name"),
    ("float", "Decimal notation"),
    ("int", "Signed integer"),
    ("uint", "Unsigned integer"),
    ("entity", "XML entity"),
];

/// strange_letter: parts of words that are no letters
pub const STRANGE: &[u32] = &[0x0903, 0x093E, 0x093F, 0x0940, 0x0949, 0x094A, 0x094B, 0x094C, 0x0982, 0x0983, 0x09BE, 0x09BF, 0x09C0, 0x09C7, 0x09C8, 0x09CB, 0x09CC, 0x09D7, 0x0A03, 0x0A3E, 0x0A3F, 0x0A40, 0x0A83, 0x0ABE, 0x0ABF, 0x0AC0, 0x0AC9, 0x0ACB, 0x0ACC, 0x0B02, 0x0B03, 0x0B3E, 0x0B40, 0x0B47, 0x0B48, 0x0B4B, 0x0B4C, 0x0B57, 0x0BBE, 0x0BBF, 0x0BC1, 0x0BC2, 0x0BC6, 0x0BC7, 0x0BC8, 0x0BCA, 0x0BCB, 0x0BCC, 0x0BD7, 0x0C01, 0x0C02, 0x0C03, 0x0C41, 0x0C42, 0x0C43, 0x0C44, 0x0C82, 0x0C83, 0x0CBE, 0x0CC0, 0x0CC1, 0x0CC2, 0x0CC3, 0x0CC4, 0x0CC7, 0x0CC8, 0x0CCA, 0x0CCB, 0x0CD5, 0x0CD6, 0x0D02, 0x0D03, 0x0D3E, 0x0D3F, 0x0D40, 0x0D46, 0x0D47, 0x0D48, 0x0D4A, 0x0D4B, 0x0D4C, 0x0D57, 0x0D82, 0x0D83, 0x0DCF, 0x0DD0, 0x0DD1, 0x0DD8, 0x0DD9, 0x0DDA, 0x0DDB, 0x0DDC, 0x0DDD, 0x0DDE, 0x0DDF, 0x0DF2, 0x0DF3, 0x0F3E, 0x0F3F, 0x0F7F, 0x102B, 0x102C, 0x1031, 0x1038, 0x103B, 0x103C, 0x1056, 0x1057, 0x1062, 0x1063, 0x1064, 0x1067, 0x1068, 0x1069, 0x106A, 0x106B, 0x106C, 0x106D, 0x1083, 0x1084, 0x1087, 0x1088, 0x1089, 0x108A, 0x108B, 0x108C, 0x108F, 0x17B6, 0x17BE, 0x17BF, 0x17C0, 0x17C1, 0x17C2, 0x17C3, 0x17C4, 0x17C5, 0x17C7, 0x17C8, 0x1923, 0x1924, 0x1925, 0x1926, 0x1929, 0x192A, 0x192B, 0x1930, 0x1931, 0x1933, 0x1934, 0x1935, 0x1936, 0x1937, 0x1938, 0x19B0, 0x19B1, 0x19B2, 0x19B3, 0x19B4, 0x19B5, 0x19B6, 0x19B7, 0x19B8, 0x19B9, 0x19BA, 0x19BB, 0x19BC, 0x19BD, 0x19BE, 0x19BF, 0x19C0, 0x19C8, 0x19C9, 0x1A19, 0x1A1A, 0x1A1B, 0x1B04, 0x1B35, 0x1B3B, 0x1B3D, 0x1B3E, 0x1B3F, 0x1B40, 0x1B41, 0x1B43, 0x1B44, 0x1B82, 0x1BA1, 0x1BA6, 0x1BA7, 0x1BAA, 0x1C24, 0x1C25, 0x1C26, 0x1C27, 0x1C28, 0x1C29, 0x1C2A, 0x1C2B, 0x1C34, 0x1C35, 0xA823, 0xA824, 0xA827, 0xA880, 0xA881, 0xA8B4, 0xA8B5, 0xA8B6, 0xA8B7, 0xA8B8, 0xA8B9, 0xA8BA, 0xA8BB, 0xA8BC, 0xA8BD, 0xA8BE, 0xA8BF, 0xA8C0, 0xA8C1, 0xA8C2, 0xA8C3, 0xA952, 0xA953, 0xAA2F, 0xAA30, 0xAA33, 0xAA34, 0xAA4D];

pub const BASE: u8 = 0;
pub const IN_URLPATH_FIRST: u8 = 57;

const fn a(test: Test, c: u8, flags: u8, to: u8, token: u8, special: Special) -> Action {
    Action { test, c, flags, to, token, special }
}

/// Actions[]; 255: the state stays
pub static STATES: [&[Action]; 77] = [
    // TPS_Base
    &[
        a(Eof, 0, 0, 255, 0, Special::None),
        a(Is, b'<', 4, 26, 0, Special::None),
        a(Ignore, 0, 0, 7, 0, Special::None),
        a(AsciiLetter, 0, 0, 2, 0, Special::None),
        a(Alpha, 0, 0, 3, 0, Special::None),
        a(Digit, 0, 0, 4, 0, Special::None),
        a(Is, b'-', 4, 5, 0, Special::None),
        a(Is, b'+', 4, 5, 0, Special::None),
        a(Is, b'&', 4, 19, 0, Special::None),
        a(Is, b'~', 4, 51, 0, Special::None),
        a(Is, b'/', 4, 50, 0, Special::None),
        a(Is, b'.', 4, 53, 0, Special::None),
        a(Any, 0, 0, 7, 0, Special::None),
    ],
    // TPS_InNumWord
    &[
        a(Eof, 0, 1, 0, 3, Special::None),
        a(Alnum, 0, 0, 1, 0, Special::None),
        a(Special, 0, 0, 1, 0, Special::None),
        a(Is, b'@', 4, 49, 0, Special::None),
        a(Is, b'/', 4, 50, 0, Special::None),
        a(Is, b'.', 4, 56, 0, Special::None),
        a(Is, b'-', 4, 68, 0, Special::None),
        a(Any, 0, 1, 0, 3, Special::None),
    ],
    // TPS_InAsciiWord
    &[
        a(Eof, 0, 1, 0, 1, Special::None),
        a(AsciiLetter, 0, 0, 255, 0, Special::None),
        a(Is, b'.', 4, 42, 0, Special::None),
        a(Is, b'.', 4, 56, 0, Special::None),
        a(Is, b'-', 4, 47, 0, Special::None),
        a(Is, b'-', 4, 64, 0, Special::None),
        a(Is, b'_', 4, 47, 0, Special::None),
        a(Is, b'@', 4, 49, 0, Special::None),
        a(Is, b':', 4, 61, 0, Special::None),
        a(Is, b'/', 4, 50, 0, Special::None),
        a(Digit, 0, 4, 48, 0, Special::None),
        a(Digit, 0, 0, 1, 0, Special::None),
        a(Alpha, 0, 0, 3, 0, Special::None),
        a(Special, 0, 0, 3, 0, Special::None),
        a(Any, 0, 1, 0, 1, Special::None),
    ],
    // TPS_InWord
    &[
        a(Eof, 0, 1, 0, 2, Special::None),
        a(Alpha, 0, 0, 255, 0, Special::None),
        a(Special, 0, 0, 255, 0, Special::None),
        a(Digit, 0, 0, 1, 0, Special::None),
        a(Is, b'-', 4, 66, 0, Special::None),
        a(Any, 0, 1, 0, 2, Special::None),
    ],
    // TPS_InUnsignedInt
    &[
        a(Eof, 0, 1, 0, 22, Special::None),
        a(Digit, 0, 0, 255, 0, Special::None),
        a(Is, b'.', 4, 42, 0, Special::None),
        a(Is, b'.', 4, 8, 0, Special::None),
        a(Is, b'e', 4, 16, 0, Special::None),
        a(Is, b'E', 4, 16, 0, Special::None),
        a(Is, b'-', 4, 47, 0, Special::None),
        a(Is, b'_', 4, 47, 0, Special::None),
        a(Is, b'@', 4, 49, 0, Special::None),
        a(AsciiLetter, 0, 4, 48, 0, Special::None),
        a(Alpha, 0, 0, 1, 0, Special::None),
        a(Special, 0, 0, 1, 0, Special::None),
        a(Is, b'/', 4, 50, 0, Special::None),
        a(Any, 0, 1, 0, 22, Special::None),
    ],
    // TPS_InSignedIntFirst
    &[
        a(Eof, 0, 2, 255, 0, Special::None),
        a(Digit, 0, 16, 6, 0, Special::None),
        a(Any, 0, 2, 255, 0, Special::None),
    ],
    // TPS_InSignedInt
    &[
        a(Eof, 0, 1, 0, 21, Special::None),
        a(Digit, 0, 0, 255, 0, Special::None),
        a(Is, b'.', 4, 10, 0, Special::None),
        a(Is, b'e', 4, 16, 0, Special::None),
        a(Is, b'E', 4, 16, 0, Special::None),
        a(Any, 0, 1, 0, 21, Special::None),
    ],
    // TPS_InSpace
    &[
        a(Eof, 0, 1, 0, 12, Special::None),
        a(Is, b'<', 1, 0, 12, Special::None),
        a(Ignore, 0, 0, 255, 0, Special::None),
        a(Is, b'-', 1, 0, 12, Special::None),
        a(Is, b'+', 1, 0, 12, Special::None),
        a(Is, b'&', 1, 0, 12, Special::None),
        a(Is, b'/', 1, 0, 12, Special::None),
        a(NotAlnum, 0, 0, 7, 0, Special::None),
        a(Any, 0, 1, 0, 12, Special::None),
    ],
    // TPS_InUDecimalFirst
    &[
        a(Eof, 0, 2, 255, 0, Special::None),
        a(Digit, 0, 16, 9, 0, Special::None),
        a(Any, 0, 2, 255, 0, Special::None),
    ],
    // TPS_InUDecimal
    &[
        a(Eof, 0, 1, 0, 20, Special::None),
        a(Digit, 0, 0, 9, 0, Special::None),
        a(Is, b'.', 4, 14, 0, Special::None),
        a(Is, b'e', 4, 16, 0, Special::None),
        a(Is, b'E', 4, 16, 0, Special::None),
        a(Any, 0, 1, 0, 20, Special::None),
    ],
    // TPS_InDecimalFirst
    &[
        a(Eof, 0, 2, 255, 0, Special::None),
        a(Digit, 0, 16, 11, 0, Special::None),
        a(Any, 0, 2, 255, 0, Special::None),
    ],
    // TPS_InDecimal
    &[
        a(Eof, 0, 1, 0, 20, Special::None),
        a(Digit, 0, 0, 11, 0, Special::None),
        a(Is, b'.', 4, 12, 0, Special::None),
        a(Is, b'e', 4, 16, 0, Special::None),
        a(Is, b'E', 4, 16, 0, Special::None),
        a(Any, 0, 1, 0, 20, Special::None),
    ],
    // TPS_InVerVersion
    &[
        a(Eof, 0, 2, 255, 0, Special::None),
        a(Digit, 0, 8, 13, 0, Special::VerVersion),
        a(Any, 0, 2, 255, 0, Special::None),
    ],
    // TPS_InSVerVersion
    &[
        a(Eof, 0, 2, 255, 0, Special::None),
        a(Digit, 0, 65, 4, 12, Special::None),
        a(Any, 0, 0, 255, 0, Special::None),
    ],
    // TPS_InVersionFirst
    &[
        a(Eof, 0, 2, 255, 0, Special::None),
        a(Digit, 0, 16, 15, 0, Special::None),
        a(Any, 0, 2, 255, 0, Special::None),
    ],
    // TPS_InVersion
    &[
        a(Eof, 0, 1, 0, 8, Special::None),
        a(Digit, 0, 0, 15, 0, Special::None),
        a(Is, b'.', 4, 14, 0, Special::None),
        a(Any, 0, 1, 0, 8, Special::None),
    ],
    // TPS_InMantissaFirst
    &[
        a(Eof, 0, 2, 255, 0, Special::None),
        a(Digit, 0, 16, 18, 0, Special::None),
        a(Is, b'+', 0, 17, 0, Special::None),
        a(Is, b'-', 0, 17, 0, Special::None),
        a(Any, 0, 2, 255, 0, Special::None),
    ],
    // TPS_InMantissaSign
    &[
        a(Eof, 0, 2, 255, 0, Special::None),
        a(Digit, 0, 16, 18, 0, Special::None),
        a(Any, 0, 2, 255, 0, Special::None),
    ],
    // TPS_InMantissa
    &[
        a(Eof, 0, 1, 0, 7, Special::None),
        a(Digit, 0, 0, 18, 0, Special::None),
        a(Any, 0, 1, 0, 7, Special::None),
    ],
    // TPS_InXMLEntityFirst
    &[
        a(Eof, 0, 2, 255, 0, Special::None),
        a(Is, b'#', 0, 21, 0, Special::None),
        a(AsciiLetter, 0, 0, 20, 0, Special::None),
        a(Is, b':', 0, 20, 0, Special::None),
        a(Is, b'_', 0, 20, 0, Special::None),
        a(Any, 0, 2, 255, 0, Special::None),
    ],
    // TPS_InXMLEntity
    &[
        a(Eof, 0, 2, 255, 0, Special::None),
        a(Alnum, 0, 0, 20, 0, Special::None),
        a(Is, b':', 0, 20, 0, Special::None),
        a(Is, b'_', 0, 20, 0, Special::None),
        a(Is, b'.', 0, 20, 0, Special::None),
        a(Is, b'-', 0, 20, 0, Special::None),
        a(Is, b';', 0, 25, 0, Special::None),
        a(Any, 0, 2, 255, 0, Special::None),
    ],
    // TPS_InXMLEntityNumFirst
    &[
        a(Eof, 0, 2, 255, 0, Special::None),
        a(Is, b'x', 0, 23, 0, Special::None),
        a(Is, b'X', 0, 23, 0, Special::None),
        a(Digit, 0, 0, 22, 0, Special::None),
        a(Any, 0, 2, 255, 0, Special::None),
    ],
    // TPS_InXMLEntityNum
    &[
        a(Eof, 0, 2, 255, 0, Special::None),
        a(Digit, 0, 0, 22, 0, Special::None),
        a(Is, b';', 0, 25, 0, Special::None),
        a(Any, 0, 2, 255, 0, Special::None),
    ],
    // TPS_InXMLEntityHexNumFirst
    &[
        a(Eof, 0, 2, 255, 0, Special::None),
        a(HexDigit, 0, 0, 24, 0, Special::None),
        a(Any, 0, 2, 255, 0, Special::None),
    ],
    // TPS_InXMLEntityHexNum
    &[
        a(Eof, 0, 2, 255, 0, Special::None),
        a(HexDigit, 0, 0, 24, 0, Special::None),
        a(Is, b';', 0, 25, 0, Special::None),
        a(Any, 0, 2, 255, 0, Special::None),
    ],
    // TPS_InXMLEntityEnd
    &[
        a(Any, 0, 17, 0, 23, Special::None),
    ],
    // TPS_InTagFirst
    &[
        a(Eof, 0, 2, 255, 0, Special::None),
        a(Is, b'/', 4, 28, 0, Special::None),
        a(Is, b'!', 4, 36, 0, Special::None),
        a(Is, b'?', 4, 27, 0, Special::None),
        a(AsciiLetter, 0, 4, 29, 0, Special::None),
        a(Is, b':', 4, 29, 0, Special::None),
        a(Is, b'_', 4, 29, 0, Special::None),
        a(Any, 0, 2, 255, 0, Special::None),
    ],
    // TPS_InXMLBegin
    &[
        a(Eof, 0, 2, 255, 0, Special::None),
        a(Is, b'x', 0, 31, 0, Special::None),
        a(Any, 0, 2, 255, 0, Special::None),
    ],
    // TPS_InTagCloseFirst
    &[
        a(Eof, 0, 2, 255, 0, Special::None),
        a(AsciiLetter, 0, 0, 29, 0, Special::None),
        a(Any, 0, 2, 255, 0, Special::None),
    ],
    // TPS_InTagName
    &[
        a(Eof, 0, 2, 255, 0, Special::None),
        a(Is, b'/', 0, 30, 0, Special::None),
        a(Is, b'>', 0, 35, 0, Special::Tags),
        a(Space, 0, 0, 31, 0, Special::Tags),
        a(Alnum, 0, 0, 255, 0, Special::None),
        a(Is, b':', 0, 255, 0, Special::None),
        a(Is, b'_', 0, 255, 0, Special::None),
        a(Is, b'.', 0, 255, 0, Special::None),
        a(Is, b'-', 0, 255, 0, Special::None),
        a(Any, 0, 2, 255, 0, Special::None),
    ],
    // TPS_InTagBeginEnd
    &[
        a(Eof, 0, 2, 255, 0, Special::None),
        a(Is, b'>', 0, 35, 0, Special::None),
        a(Any, 0, 2, 255, 0, Special::None),
    ],
    // TPS_InTag
    &[
        a(Eof, 0, 2, 255, 0, Special::None),
        a(Is, b'>', 0, 35, 0, Special::Tags),
        a(Is, b'\'', 0, 32, 0, Special::None),
        a(Is, b'"', 0, 33, 0, Special::None),
        a(AsciiLetter, 0, 0, 255, 0, Special::None),
        a(Digit, 0, 0, 255, 0, Special::None),
        a(Is, b'=', 0, 255, 0, Special::None),
        a(Is, b'-', 0, 255, 0, Special::None),
        a(Is, b'_', 0, 255, 0, Special::None),
        a(Is, b'#', 0, 255, 0, Special::None),
        a(Is, b'/', 0, 255, 0, Special::None),
        a(Is, b':', 0, 255, 0, Special::None),
        a(Is, b'.', 0, 255, 0, Special::None),
        a(Is, b'&', 0, 255, 0, Special::None),
        a(Is, b'?', 0, 255, 0, Special::None),
        a(Is, b'%', 0, 255, 0, Special::None),
        a(Is, b'~', 0, 255, 0, Special::None),
        a(Space, 0, 0, 255, 0, Special::Tags),
        a(Any, 0, 2, 255, 0, Special::None),
    ],
    // TPS_InTagEscapeK
    &[
        a(Eof, 0, 2, 255, 0, Special::None),
        a(Is, b'\\', 4, 34, 0, Special::None),
        a(Is, b'\'', 0, 31, 0, Special::None),
        a(Any, 0, 0, 32, 0, Special::None),
    ],
    // TPS_InTagEscapeKK
    &[
        a(Eof, 0, 2, 255, 0, Special::None),
        a(Is, b'\\', 4, 34, 0, Special::None),
        a(Is, b'"', 0, 31, 0, Special::None),
        a(Any, 0, 0, 33, 0, Special::None),
    ],
    // TPS_InTagBackSleshed
    &[
        a(Eof, 0, 2, 255, 0, Special::None),
        a(Any, 0, 32, 255, 0, Special::None),
    ],
    // TPS_InTagEnd
    &[
        a(Any, 0, 65, 0, 13, Special::None),
    ],
    // TPS_InCommentFirst
    &[
        a(Eof, 0, 2, 255, 0, Special::None),
        a(Is, b'-', 0, 37, 0, Special::None),
        a(Is, b'D', 0, 31, 0, Special::None),
        a(Is, b'd', 0, 31, 0, Special::None),
        a(Any, 0, 2, 255, 0, Special::None),
    ],
    // TPS_InCommentLast
    &[
        a(Eof, 0, 2, 255, 0, Special::None),
        a(Is, b'-', 0, 38, 0, Special::None),
        a(Any, 0, 2, 255, 0, Special::None),
    ],
    // TPS_InComment
    &[
        a(Eof, 0, 2, 255, 0, Special::None),
        a(Is, b'-', 0, 39, 0, Special::None),
        a(Any, 0, 0, 255, 0, Special::None),
    ],
    // TPS_InCloseCommentFirst
    &[
        a(Eof, 0, 2, 255, 0, Special::None),
        a(Is, b'-', 0, 40, 0, Special::None),
        a(Any, 0, 0, 38, 0, Special::None),
    ],
    // TPS_InCloseCommentLast
    &[
        a(Eof, 0, 2, 255, 0, Special::None),
        a(Is, b'-', 0, 255, 0, Special::None),
        a(Is, b'>', 0, 41, 0, Special::None),
        a(Any, 0, 0, 38, 0, Special::None),
    ],
    // TPS_InCommentEnd
    &[
        a(Any, 0, 65, 0, 13, Special::None),
    ],
    // TPS_InHostFirstDomain
    &[
        a(Eof, 0, 2, 255, 0, Special::None),
        a(AsciiLetter, 0, 0, 43, 0, Special::None),
        a(Digit, 0, 0, 48, 0, Special::None),
        a(Any, 0, 2, 255, 0, Special::None),
    ],
    // TPS_InHostDomainSecond
    &[
        a(Eof, 0, 2, 255, 0, Special::None),
        a(AsciiLetter, 0, 0, 44, 0, Special::None),
        a(Digit, 0, 4, 48, 0, Special::None),
        a(Is, b'-', 4, 47, 0, Special::None),
        a(Is, b'_', 4, 47, 0, Special::None),
        a(Is, b'.', 4, 42, 0, Special::None),
        a(Is, b'@', 4, 49, 0, Special::None),
        a(Any, 0, 2, 255, 0, Special::None),
    ],
    // TPS_InHostDomain
    &[
        a(Eof, 0, 65, 0, 6, Special::None),
        a(AsciiLetter, 0, 0, 44, 0, Special::None),
        a(Digit, 0, 4, 48, 0, Special::None),
        a(Is, b':', 4, 45, 0, Special::None),
        a(Is, b'-', 4, 47, 0, Special::None),
        a(Is, b'_', 4, 47, 0, Special::None),
        a(Is, b'.', 4, 42, 0, Special::None),
        a(Is, b'@', 4, 49, 0, Special::None),
        a(Digit, 0, 2, 255, 0, Special::None),
        a(StopHost, 0, 65, 58, 6, Special::None),
        a(Is, b'/', 4, 60, 0, Special::None),
        a(Any, 0, 65, 0, 6, Special::None),
    ],
    // TPS_InPortFirst
    &[
        a(Eof, 0, 2, 255, 0, Special::None),
        a(Digit, 0, 0, 46, 0, Special::None),
        a(Any, 0, 2, 255, 0, Special::None),
    ],
    // TPS_InPort
    &[
        a(Eof, 0, 65, 0, 6, Special::None),
        a(Digit, 0, 0, 46, 0, Special::None),
        a(StopHost, 0, 65, 58, 6, Special::None),
        a(Is, b'/', 4, 60, 0, Special::None),
        a(Any, 0, 65, 0, 6, Special::None),
    ],
    // TPS_InHostFirstAN
    &[
        a(Eof, 0, 2, 255, 0, Special::None),
        a(Digit, 0, 0, 48, 0, Special::None),
        a(AsciiLetter, 0, 0, 48, 0, Special::None),
        a(Any, 0, 2, 255, 0, Special::None),
    ],
    // TPS_InHost
    &[
        a(Eof, 0, 2, 255, 0, Special::None),
        a(Digit, 0, 0, 48, 0, Special::None),
        a(AsciiLetter, 0, 0, 48, 0, Special::None),
        a(Is, b'@', 4, 49, 0, Special::None),
        a(Is, b'.', 4, 42, 0, Special::None),
        a(Is, b'-', 4, 47, 0, Special::None),
        a(Is, b'_', 4, 47, 0, Special::None),
        a(Any, 0, 2, 255, 0, Special::None),
    ],
    // TPS_InEmail
    &[
        a(StopHost, 0, 2, 255, 0, Special::None),
        a(Host, 0, 65, 0, 4, Special::None),
        a(Any, 0, 2, 255, 0, Special::None),
    ],
    // TPS_InFileFirst
    &[
        a(Eof, 0, 2, 255, 0, Special::None),
        a(AsciiLetter, 0, 0, 55, 0, Special::None),
        a(Digit, 0, 0, 55, 0, Special::None),
        a(Is, b'.', 0, 52, 0, Special::None),
        a(Is, b'_', 0, 55, 0, Special::None),
        a(Is, b'~', 4, 51, 0, Special::None),
        a(Any, 0, 2, 255, 0, Special::None),
    ],
    // TPS_InFileTwiddle
    &[
        a(Eof, 0, 2, 255, 0, Special::None),
        a(AsciiLetter, 0, 0, 55, 0, Special::None),
        a(Digit, 0, 0, 55, 0, Special::None),
        a(Is, b'_', 0, 55, 0, Special::None),
        a(Is, b'/', 0, 50, 0, Special::None),
        a(Any, 0, 2, 255, 0, Special::None),
    ],
    // TPS_InPathFirst
    &[
        a(Eof, 0, 2, 255, 0, Special::None),
        a(AsciiLetter, 0, 0, 55, 0, Special::None),
        a(Digit, 0, 0, 55, 0, Special::None),
        a(Is, b'_', 0, 55, 0, Special::None),
        a(Is, b'.', 0, 54, 0, Special::None),
        a(Is, b'/', 0, 50, 0, Special::None),
        a(Any, 0, 2, 255, 0, Special::None),
    ],
    // TPS_InPathFirstFirst
    &[
        a(Eof, 0, 2, 255, 0, Special::None),
        a(Is, b'.', 0, 54, 0, Special::None),
        a(Is, b'/', 0, 50, 0, Special::None),
        a(Any, 0, 2, 255, 0, Special::None),
    ],
    // TPS_InPathSecond
    &[
        a(Eof, 0, 17, 0, 19, Special::None),
        a(Is, b'/', 4, 50, 0, Special::None),
        a(Is, b'/', 17, 0, 19, Special::None),
        a(Space, 0, 17, 0, 19, Special::None),
        a(Any, 0, 2, 255, 0, Special::None),
    ],
    // TPS_InFile
    &[
        a(Eof, 0, 1, 0, 19, Special::None),
        a(AsciiLetter, 0, 0, 55, 0, Special::None),
        a(Digit, 0, 0, 55, 0, Special::None),
        a(Is, b'.', 4, 56, 0, Special::None),
        a(Is, b'_', 0, 55, 0, Special::None),
        a(Is, b'-', 0, 55, 0, Special::None),
        a(Is, b'/', 4, 50, 0, Special::None),
        a(Any, 0, 1, 0, 19, Special::None),
    ],
    // TPS_InFileNext
    &[
        a(Eof, 0, 2, 255, 0, Special::None),
        a(AsciiLetter, 0, 16, 55, 0, Special::None),
        a(Digit, 0, 16, 55, 0, Special::None),
        a(Is, b'_', 16, 55, 0, Special::None),
        a(Any, 0, 2, 255, 0, Special::None),
    ],
    // TPS_InURLPathFirst
    &[
        a(Eof, 0, 2, 255, 0, Special::None),
        a(UrlChar, 0, 0, 59, 0, Special::None),
        a(Any, 0, 2, 255, 0, Special::None),
    ],
    // TPS_InURLPathStart
    &[
        a(Any, 0, 0, 59, 0, Special::None),
    ],
    // TPS_InURLPath
    &[
        a(Eof, 0, 1, 0, 18, Special::None),
        a(UrlChar, 0, 0, 59, 0, Special::None),
        a(Any, 0, 1, 0, 18, Special::None),
    ],
    // TPS_InFURL
    &[
        a(Eof, 0, 2, 255, 0, Special::None),
        a(UrlPath, 0, 65, 0, 5, Special::Furl),
        a(Any, 0, 2, 255, 0, Special::None),
    ],
    // TPS_InProtocolFirst
    &[
        a(Eof, 0, 2, 255, 0, Special::None),
        a(Is, b'/', 0, 62, 0, Special::None),
        a(Any, 0, 2, 255, 0, Special::None),
    ],
    // TPS_InProtocolSecond
    &[
        a(Eof, 0, 2, 255, 0, Special::None),
        a(Is, b'/', 0, 63, 0, Special::None),
        a(Any, 0, 2, 255, 0, Special::None),
    ],
    // TPS_InProtocolEnd
    &[
        a(Any, 0, 65, 0, 14, Special::None),
    ],
    // TPS_InHyphenAsciiWordFirst
    &[
        a(Eof, 0, 2, 255, 0, Special::None),
        a(AsciiLetter, 0, 0, 65, 0, Special::None),
        a(Alpha, 0, 0, 67, 0, Special::None),
        a(Digit, 0, 0, 70, 0, Special::None),
        a(Any, 0, 2, 255, 0, Special::None),
    ],
    // TPS_InHyphenAsciiWord
    &[
        a(Eof, 0, 65, 71, 16, Special::Hyphen),
        a(AsciiLetter, 0, 0, 65, 0, Special::None),
        a(Alpha, 0, 0, 67, 0, Special::None),
        a(Special, 0, 0, 67, 0, Special::None),
        a(Digit, 0, 0, 69, 0, Special::None),
        a(Is, b'-', 4, 64, 0, Special::None),
        a(Any, 0, 65, 71, 16, Special::Hyphen),
    ],
    // TPS_InHyphenWordFirst
    &[
        a(Eof, 0, 2, 255, 0, Special::None),
        a(Alpha, 0, 0, 67, 0, Special::None),
        a(Digit, 0, 0, 70, 0, Special::None),
        a(Any, 0, 2, 255, 0, Special::None),
    ],
    // TPS_InHyphenWord
    &[
        a(Eof, 0, 65, 71, 17, Special::Hyphen),
        a(Alpha, 0, 0, 67, 0, Special::None),
        a(Special, 0, 0, 67, 0, Special::None),
        a(Digit, 0, 0, 69, 0, Special::None),
        a(Is, b'-', 4, 66, 0, Special::None),
        a(Any, 0, 65, 71, 17, Special::Hyphen),
    ],
    // TPS_InHyphenNumWordFirst
    &[
        a(Eof, 0, 2, 255, 0, Special::None),
        a(Alpha, 0, 0, 69, 0, Special::None),
        a(Digit, 0, 0, 70, 0, Special::None),
        a(Any, 0, 2, 255, 0, Special::None),
    ],
    // TPS_InHyphenNumWord
    &[
        a(Eof, 0, 65, 71, 15, Special::Hyphen),
        a(Alnum, 0, 0, 69, 0, Special::None),
        a(Special, 0, 0, 69, 0, Special::None),
        a(Is, b'-', 4, 68, 0, Special::None),
        a(Any, 0, 65, 71, 15, Special::Hyphen),
    ],
    // TPS_InHyphenDigitLookahead
    &[
        a(Eof, 0, 2, 255, 0, Special::None),
        a(Digit, 0, 0, 70, 0, Special::None),
        a(Alpha, 0, 0, 69, 0, Special::None),
        a(Special, 0, 0, 69, 0, Special::None),
        a(Any, 0, 2, 255, 0, Special::None),
    ],
    // TPS_InParseHyphen
    &[
        a(Eof, 0, 8, 0, 0, Special::None),
        a(AsciiLetter, 0, 0, 74, 0, Special::None),
        a(Alpha, 0, 0, 73, 0, Special::None),
        a(Digit, 0, 4, 76, 0, Special::None),
        a(Is, b'-', 4, 72, 0, Special::None),
        a(Any, 0, 8, 0, 0, Special::None),
    ],
    // TPS_InParseHyphenHyphen
    &[
        a(Eof, 0, 2, 255, 0, Special::None),
        a(Alnum, 0, 17, 71, 12, Special::None),
        a(Special, 0, 17, 71, 12, Special::None),
        a(Any, 0, 2, 255, 0, Special::None),
    ],
    // TPS_InHyphenWordPart
    &[
        a(Eof, 0, 1, 0, 10, Special::None),
        a(Alpha, 0, 0, 73, 0, Special::None),
        a(Special, 0, 0, 73, 0, Special::None),
        a(Digit, 0, 0, 75, 0, Special::None),
        a(Any, 0, 1, 71, 10, Special::None),
    ],
    // TPS_InHyphenAsciiWordPart
    &[
        a(Eof, 0, 1, 0, 11, Special::None),
        a(AsciiLetter, 0, 0, 74, 0, Special::None),
        a(Alpha, 0, 0, 73, 0, Special::None),
        a(Special, 0, 0, 73, 0, Special::None),
        a(Digit, 0, 0, 75, 0, Special::None),
        a(Any, 0, 1, 71, 11, Special::None),
    ],
    // TPS_InHyphenNumWordPart
    &[
        a(Eof, 0, 1, 0, 9, Special::None),
        a(Alnum, 0, 0, 75, 0, Special::None),
        a(Special, 0, 0, 75, 0, Special::None),
        a(Any, 0, 1, 71, 9, Special::None),
    ],
    // TPS_InHyphenUnsignedInt
    &[
        a(Eof, 0, 2, 255, 0, Special::None),
        a(Digit, 0, 0, 255, 0, Special::None),
        a(Alpha, 0, 16, 75, 0, Special::None),
        a(Special, 0, 16, 75, 0, Special::None),
        a(Any, 0, 2, 255, 0, Special::None),
    ],
];
