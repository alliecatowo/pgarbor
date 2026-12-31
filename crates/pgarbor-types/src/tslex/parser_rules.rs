//! State-transition rule tables for the `default` text-search parser.
use super::*;
use Do::{Commit, Emit, EmitClear, EmitCommit, Merge, Next, Pop, Push, Rerun, RerunClear};
use When::{Alnum, Alpha, Any, Ascii, Blank, Digit, Eof, Mark, UrlChar, XDigit, C};

const RULES_BASE: &[Rule] = &[
    stay(Eof, Next),
    r(C(b'<'), Push, S::TagFirst),
    r(When::Ignored, Next, S::Space),
    r(Ascii, Next, S::AsciiWord),
    r(Alpha, Next, S::Word),
    r(Digit, Next, S::UInt),
    r(C(b'-'), Push, S::SignedIntFirst),
    r(C(b'+'), Push, S::SignedIntFirst),
    r(C(b'&'), Push, S::EntityFirst),
    r(C(b'~'), Push, S::FileTwiddle),
    r(C(b'/'), Push, S::FileFirst),
    r(C(b'.'), Push, S::PathFirstFirst),
    r(Any, Next, S::Space),
];
const RULES_NUM_WORD: &[Rule] = &[
    emit(Eof, NUMWORD),
    r(Alnum, Next, S::NumWord),
    r(Mark, Next, S::NumWord),
    r(C(b'@'), Push, S::Email),
    r(C(b'/'), Push, S::FileFirst),
    r(C(b'.'), Push, S::FileNext),
    r(C(b'-'), Push, S::HNumWordFirst),
    emit(Any, NUMWORD),
];
const RULES_ASCII_WORD: &[Rule] = &[
    emit(Eof, ASCIIWORD),
    stay(Ascii, Next),
    r(C(b'.'), Push, S::HostFirstDomain),
    r(C(b'.'), Push, S::FileNext),
    r(C(b'-'), Push, S::HostFirstAN),
    r(C(b'-'), Push, S::HAsciiWordFirst),
    r(C(b'_'), Push, S::HostFirstAN),
    r(C(b'@'), Push, S::Email),
    r(C(b':'), Push, S::ProtocolFirst),
    r(C(b'/'), Push, S::FileFirst),
    r(Digit, Push, S::Host),
    r(Digit, Next, S::NumWord),
    r(Alpha, Next, S::Word),
    r(Mark, Next, S::Word),
    emit(Any, ASCIIWORD),
];
const RULES_WORD: &[Rule] = &[
    emit(Eof, WORD),
    stay(Alpha, Next),
    stay(Mark, Next),
    r(Digit, Next, S::NumWord),
    r(C(b'-'), Push, S::HWordFirst),
    emit(Any, WORD),
];
const RULES_U_INT: &[Rule] = &[
    emit(Eof, UNSIGNEDINT),
    stay(Digit, Next),
    r(C(b'.'), Push, S::HostFirstDomain),
    r(C(b'.'), Push, S::UDecimalFirst),
    r(C(b'e'), Push, S::MantissaFirst),
    r(C(b'E'), Push, S::MantissaFirst),
    r(C(b'-'), Push, S::HostFirstAN),
    r(C(b'_'), Push, S::HostFirstAN),
    r(C(b'@'), Push, S::Email),
    r(Ascii, Push, S::Host),
    r(Alpha, Next, S::NumWord),
    r(Mark, Next, S::NumWord),
    r(C(b'/'), Push, S::FileFirst),
    emit(Any, UNSIGNEDINT),
];
const RULES_SIGNED_INT_FIRST: &[Rule] = &[POP_EOF, r(Digit, Commit, S::SignedInt), POP];
const RULES_SIGNED_INT: &[Rule] = &[
    emit(Eof, SIGNEDINT),
    stay(Digit, Next),
    r(C(b'.'), Push, S::DecimalFirst),
    r(C(b'e'), Push, S::MantissaFirst),
    r(C(b'E'), Push, S::MantissaFirst),
    emit(Any, SIGNEDINT),
];
const RULES_SPACE: &[Rule] = &[
    emit(Eof, SPACE),
    emit(C(b'<'), SPACE),
    stay(When::Ignored, Next),
    emit(C(b'-'), SPACE),
    emit(C(b'+'), SPACE),
    emit(C(b'&'), SPACE),
    emit(C(b'/'), SPACE),
    r(When::NotAlnum, Next, S::Space),
    emit(Any, SPACE),
];
const RULES_U_DECIMAL_FIRST: &[Rule] = &[POP_EOF, r(Digit, Commit, S::UDecimal), POP];
const RULES_U_DECIMAL: &[Rule] = &[
    emit(Eof, DECIMAL),
    r(Digit, Next, S::UDecimal),
    r(C(b'.'), Push, S::VersionFirst),
    r(C(b'e'), Push, S::MantissaFirst),
    r(C(b'E'), Push, S::MantissaFirst),
    emit(Any, DECIMAL),
];
const RULES_DECIMAL_FIRST: &[Rule] = &[POP_EOF, r(Digit, Commit, S::Decimal), POP];
const RULES_DECIMAL: &[Rule] = &[
    emit(Eof, DECIMAL),
    r(Digit, Next, S::Decimal),
    r(C(b'.'), Push, S::VerVersion),
    r(C(b'e'), Push, S::MantissaFirst),
    r(C(b'E'), Push, S::MantissaFirst),
    emit(Any, DECIMAL),
];
const RULES_VER_VERSION: &[Rule] = &[POP_EOF, r(Digit, RerunClear, S::SemVerVersion), POP];
const RULES_SEM_VER_VERSION: &[Rule] = &[
    Rule(Digit, EmitClear(SPACE), Some(S::Base), Special::Rewind),
    stay(Any, Next),
];
const RULES_VERSION_FIRST: &[Rule] = &[POP_EOF, r(Digit, Commit, S::Version), POP];
const RULES_VERSION: &[Rule] = &[
    emit(Eof, VERSION),
    stay(Digit, Next),
    r(C(b'.'), Push, S::VersionFirst),
    emit(Any, VERSION),
];
const RULES_MANTISSA_FIRST: &[Rule] = &[
    POP_EOF,
    r(Digit, Commit, S::Mantissa),
    r(C(b'+'), Next, S::MantissaSign),
    r(C(b'-'), Next, S::MantissaSign),
    POP
];
const RULES_MANTISSA_SIGN: &[Rule] = &[POP_EOF, r(Digit, Commit, S::Mantissa), POP];
const RULES_MANTISSA: &[Rule] = &[emit(Eof, SFLOAT), stay(Digit, Next), emit(Any, SFLOAT)];
const RULES_ENTITY_FIRST: &[Rule] = &[
    POP_EOF,
    r(C(b'#'), Next, S::EntityNumFirst),
    r(Ascii, Next, S::Entity),
    r(C(b':'), Next, S::Entity),
    r(C(b'_'), Next, S::Entity),
    POP
];
const RULES_ENTITY: &[Rule] = &[
    POP_EOF,
    stay(Alnum, Next),
    stay(C(b':'), Next),
    stay(C(b'_'), Next),
    stay(C(b'.'), Next),
    stay(C(b'-'), Next),
    r(C(b';'), Next, S::EntityEnd),
    POP
];
const RULES_ENTITY_NUM_FIRST: &[Rule] = &[
    POP_EOF,
    r(C(b'x'), Next, S::EntityHexFirst),
    r(C(b'X'), Next, S::EntityHexFirst),
    r(Digit, Next, S::EntityNum),
    POP
];
const RULES_ENTITY_HEX_FIRST: &[Rule] = &[POP_EOF, r(XDigit, Next, S::EntityHex), POP];
const RULES_ENTITY_NUM: &[Rule] = &[POP_EOF, stay(Digit, Next), r(C(b';'), Next, S::EntityEnd), POP];
const RULES_ENTITY_HEX: &[Rule] = &[POP_EOF, stay(XDigit, Next), r(C(b';'), Next, S::EntityEnd), POP];
const RULES_ENTITY_END: &[Rule] = &[Rule(Any, EmitCommit(ENTITY), Some(S::Base), Special::None)];
const RULES_TAG_FIRST: &[Rule] = &[
    POP_EOF,
    r(C(b'/'), Push, S::TagCloseFirst),
    r(C(b'!'), Push, S::CommentFirst),
    r(C(b'?'), Push, S::XmlBegin),
    r(Ascii, Push, S::TagName),
    r(C(b':'), Push, S::TagName),
    r(C(b'_'), Push, S::TagName),
    POP
];
const RULES_XML_BEGIN: &[Rule] = &[POP_EOF, r(C(b'x'), Next, S::Tag), r(C(b'X'), Next, S::Tag), POP];
const RULES_TAG_CLOSE_FIRST: &[Rule] = &[POP_EOF, r(Ascii, Next, S::TagName), POP];
const RULES_TAG_NAME: &[Rule] = &[
    POP_EOF,
    r(C(b'/'), Next, S::TagBeginEnd),
    Rule(C(b'>'), Next, Some(S::TagEnd), Special::Tags),
    Rule(Blank, Next, Some(S::Tag), Special::Tags),
    stay(Alnum, Next),
    stay(C(b':'), Next),
    stay(C(b'_'), Next),
    stay(C(b'.'), Next),
    stay(C(b'-'), Next),
    POP
];
const RULES_TAG_BEGIN_END: &[Rule] = &[POP_EOF, r(C(b'>'), Next, S::TagEnd), POP];
const RULES_TAG: &[Rule] = &[
    POP_EOF,
    Rule(C(b'>'), Next, Some(S::TagEnd), Special::Tags),
    r(C(b'\''), Next, S::TagQuote),
    r(C(b'"'), Next, S::TagDQuote),
    stay(Ascii, Next),
    stay(Digit, Next),
    stay(C(b'='), Next),
    stay(C(b'-'), Next),
    stay(C(b'_'), Next),
    stay(C(b'#'), Next),
    stay(C(b'/'), Next),
    stay(C(b':'), Next),
    stay(C(b'.'), Next),
    stay(C(b'&'), Next),
    stay(C(b'?'), Next),
    stay(C(b'%'), Next),
    stay(C(b'~'), Next),
    Rule(Blank, Next, None, Special::Tags),
    POP
];
const RULES_TAG_QUOTE: &[Rule] = &[
    POP_EOF,
    r(C(b'\\'), Push, S::TagEscape),
    r(C(b'\''), Next, S::Tag),
    r(Any, Next, S::TagQuote),
];
const RULES_TAG_D_QUOTE: &[Rule] = &[
    POP_EOF,
    r(C(b'\\'), Push, S::TagEscape),
    r(C(b'"'), Next, S::Tag),
    r(Any, Next, S::TagDQuote),
];
const RULES_TAG_ESCAPE: &[Rule] = &[POP_EOF, stay(Any, Merge)];
const RULES_TAG_END: &[Rule] = &[Rule(Any, EmitClear(TAG), Some(S::Base), Special::None)];
const RULES_COMMENT_FIRST: &[Rule] = &[
    POP_EOF,
    r(C(b'-'), Next, S::CommentLast),
    r(C(b'D'), Next, S::Tag),
    r(C(b'd'), Next, S::Tag),
    POP
];
const RULES_COMMENT_LAST: &[Rule] = &[POP_EOF, r(C(b'-'), Next, S::Comment), POP];
const RULES_COMMENT: &[Rule] = &[POP_EOF, r(C(b'-'), Next, S::CloseCommentFirst), stay(Any, Next)];
const RULES_CLOSE_COMMENT_FIRST: &[Rule] = &[POP_EOF, r(C(b'-'), Next, S::CloseCommentLast), r(Any, Next, S::Comment)];
const RULES_CLOSE_COMMENT_LAST: &[Rule] = &[
    POP_EOF,
    stay(C(b'-'), Next),
    r(C(b'>'), Next, S::CommentEnd),
    r(Any, Next, S::Comment),
];
const RULES_COMMENT_END: &[Rule] = &[Rule(Any, EmitClear(TAG), Some(S::Base), Special::None)];
const RULES_HOST_FIRST_DOMAIN: &[Rule] = &[POP_EOF, r(Ascii, Next, S::HostDomainSecond), r(Digit, Next, S::Host), POP];
const RULES_HOST_DOMAIN_SECOND: &[Rule] = &[
    POP_EOF,
    r(Ascii, Next, S::HostDomain),
    r(Digit, Push, S::Host),
    r(C(b'-'), Push, S::HostFirstAN),
    r(C(b'_'), Push, S::HostFirstAN),
    r(C(b'.'), Push, S::HostFirstDomain),
    r(C(b'@'), Push, S::Email),
    POP
];
const RULES_HOST_DOMAIN: &[Rule] = &[
    Rule(Eof, EmitClear(HOST), Some(S::Base), Special::None),
    r(Ascii, Next, S::HostDomain),
    r(Digit, Push, S::Host),
    r(C(b':'), Push, S::PortFirst),
    r(C(b'-'), Push, S::HostFirstAN),
    r(C(b'_'), Push, S::HostFirstAN),
    r(C(b'.'), Push, S::HostFirstDomain),
    r(C(b'@'), Push, S::Email),
    stay(Digit, Pop),
    Rule(When::StopHost, EmitClear(HOST), Some(S::UrlPathStart), Special::None),
    r(C(b'/'), Push, S::Furl),
    Rule(Any, EmitClear(HOST), Some(S::Base), Special::None),
];
const RULES_PORT_FIRST: &[Rule] = &[POP_EOF, r(Digit, Next, S::Port), POP];
const RULES_PORT: &[Rule] = &[
    Rule(Eof, EmitClear(HOST), Some(S::Base), Special::None),
    r(Digit, Next, S::Port),
    Rule(When::StopHost, EmitClear(HOST), Some(S::UrlPathStart), Special::None),
    r(C(b'/'), Push, S::Furl),
    Rule(Any, EmitClear(HOST), Some(S::Base), Special::None),
];
const RULES_HOST_FIRST_AN: &[Rule] = &[POP_EOF, r(Digit, Next, S::Host), r(Ascii, Next, S::Host), POP];
const RULES_HOST: &[Rule] = &[
    POP_EOF,
    r(Digit, Next, S::Host),
    r(Ascii, Next, S::Host),
    r(C(b'@'), Push, S::Email),
    r(C(b'.'), Push, S::HostFirstDomain),
    r(C(b'-'), Push, S::HostFirstAN),
    r(C(b'_'), Push, S::HostFirstAN),
    POP
];
const RULES_EMAIL: &[Rule] = &[
    stay(When::StopHost, Pop),
    Rule(When::HostAhead, EmitClear(EMAIL), Some(S::Base), Special::None),
    POP
];
const RULES_FILE_FIRST: &[Rule] = &[
    POP_EOF,
    r(Ascii, Next, S::File),
    r(Digit, Next, S::File),
    r(C(b'.'), Next, S::PathFirst),
    r(C(b'_'), Next, S::File),
    r(C(b'~'), Push, S::FileTwiddle),
    POP
];
const RULES_FILE_TWIDDLE: &[Rule] = &[
    POP_EOF,
    r(Ascii, Next, S::File),
    r(Digit, Next, S::File),
    r(C(b'_'), Next, S::File),
    r(C(b'/'), Next, S::FileFirst),
    POP
];
const RULES_PATH_FIRST: &[Rule] = &[
    POP_EOF,
    r(Ascii, Next, S::File),
    r(Digit, Next, S::File),
    r(C(b'_'), Next, S::File),
    r(C(b'.'), Next, S::PathSecond),
    r(C(b'/'), Next, S::FileFirst),
    POP
];
const RULES_PATH_FIRST_FIRST: &[Rule] = &[POP_EOF, r(C(b'.'), Next, S::PathSecond), r(C(b'/'), Next, S::FileFirst), POP];
const RULES_PATH_SECOND: &[Rule] = &[
    Rule(Eof, EmitCommit(FILEPATH), Some(S::Base), Special::None),
    r(C(b'/'), Push, S::FileFirst),
    Rule(C(b'/'), EmitCommit(FILEPATH), Some(S::Base), Special::None),
    Rule(Blank, EmitCommit(FILEPATH), Some(S::Base), Special::None),
    POP
];
const RULES_FILE: &[Rule] = &[
    emit(Eof, FILEPATH),
    r(Ascii, Next, S::File),
    r(Digit, Next, S::File),
    r(C(b'.'), Push, S::FileNext),
    r(C(b'_'), Next, S::File),
    r(C(b'-'), Next, S::File),
    r(C(b'/'), Push, S::FileFirst),
    emit(Any, FILEPATH),
];
const RULES_FILE_NEXT: &[Rule] = &[
    POP_EOF,
    r(Ascii, Commit, S::File),
    r(Digit, Commit, S::File),
    r(C(b'_'), Commit, S::File),
    POP
];
const RULES_URL_PATH_FIRST: &[Rule] = &[POP_EOF, r(UrlChar, Next, S::UrlPath), POP];
const RULES_URL_PATH_START: &[Rule] = &[r(Any, Next, S::UrlPath)];
const RULES_URL_PATH: &[Rule] = &[emit(Eof, URLPATH), r(UrlChar, Next, S::UrlPath), emit(Any, URLPATH)];
const RULES_FURL: &[Rule] = &[
    POP_EOF,
    Rule(When::PathAhead, EmitClear(URL), Some(S::Base), Special::Url),
    POP
];
const RULES_PROTOCOL_FIRST: &[Rule] = &[POP_EOF, r(C(b'/'), Next, S::ProtocolSecond), POP];
const RULES_PROTOCOL_SECOND: &[Rule] = &[POP_EOF, r(C(b'/'), Next, S::ProtocolEnd), POP];
const RULES_PROTOCOL_END: &[Rule] = &[Rule(Any, EmitClear(PROTOCOL), Some(S::Base), Special::None)];
const RULES_H_ASCII_WORD_FIRST: &[Rule] = &[
    POP_EOF,
    r(Ascii, Next, S::HAsciiWord),
    r(Alpha, Next, S::HWord),
    r(Digit, Next, S::HDigitLookahead),
    POP
];
const RULES_H_ASCII_WORD: &[Rule] = &[
    Rule(Eof, EmitClear(ASCIIHWORD), Some(S::Hyphen), Special::Hyphen),
    r(Ascii, Next, S::HAsciiWord),
    r(Alpha, Next, S::HWord),
    r(Mark, Next, S::HWord),
    r(Digit, Next, S::HNumWord),
    r(C(b'-'), Push, S::HAsciiWordFirst),
    Rule(Any, EmitClear(ASCIIHWORD), Some(S::Hyphen), Special::Hyphen),
];
const RULES_H_WORD_FIRST: &[Rule] = &[POP_EOF, r(Alpha, Next, S::HWord), r(Digit, Next, S::HDigitLookahead), POP];
const RULES_H_WORD: &[Rule] = &[
    Rule(Eof, EmitClear(HWORD), Some(S::Hyphen), Special::Hyphen),
    stay(Alpha, Next),
    stay(Mark, Next),
    r(Digit, Next, S::HNumWord),
    r(C(b'-'), Push, S::HWordFirst),
    Rule(Any, EmitClear(HWORD), Some(S::Hyphen), Special::Hyphen),
];
const RULES_H_NUM_WORD_FIRST: &[Rule] = &[POP_EOF, r(Alpha, Next, S::HNumWord), r(Digit, Next, S::HDigitLookahead), POP];
const RULES_H_NUM_WORD: &[Rule] = &[
    Rule(Eof, EmitClear(NUMHWORD), Some(S::Hyphen), Special::Hyphen),
    stay(Alnum, Next),
    stay(Mark, Next),
    r(C(b'-'), Push, S::HNumWordFirst),
    Rule(Any, EmitClear(NUMHWORD), Some(S::Hyphen), Special::Hyphen),
];
const RULES_H_DIGIT_LOOKAHEAD: &[Rule] = &[
    POP_EOF,
    stay(Digit, Next),
    r(Alpha, Next, S::HNumWord),
    r(Mark, Next, S::HNumWord),
    POP
];
const RULES_HYPHEN: &[Rule] = &[
    r(Eof, Rerun, S::Base),
    r(Ascii, Next, S::HAsciiWordPart),
    r(Alpha, Next, S::HWordPart),
    r(Digit, Push, S::HUInt),
    r(C(b'-'), Push, S::HyphenHyphen),
    r(Any, Rerun, S::Base),
];
const RULES_HYPHEN_HYPHEN: &[Rule] = &[
    POP_EOF,
    Rule(Alnum, EmitCommit(SPACE), Some(S::Hyphen), Special::None),
    Rule(Mark, EmitCommit(SPACE), Some(S::Hyphen), Special::None),
    POP
];
const RULES_H_WORD_PART: &[Rule] = &[
    emit(Eof, PART),
    stay(Alpha, Next),
    stay(Mark, Next),
    r(Digit, Next, S::HNumWordPart),
    Rule(Any, Emit(PART), Some(S::Hyphen), Special::None),
];
const RULES_H_ASCII_WORD_PART: &[Rule] = &[
    emit(Eof, ASCIIPART),
    stay(Ascii, Next),
    r(Alpha, Next, S::HWordPart),
    r(Mark, Next, S::HWordPart),
    r(Digit, Next, S::HNumWordPart),
    Rule(Any, Emit(ASCIIPART), Some(S::Hyphen), Special::None),
];
const RULES_H_NUM_WORD_PART: &[Rule] = &[
    emit(Eof, NUMPART),
    stay(Alnum, Next),
    stay(Mark, Next),
    Rule(Any, Emit(NUMPART), Some(S::Hyphen), Special::None),
];
const RULES_HU_INT: &[Rule] = &[
    POP_EOF,
    stay(Digit, Next),
    r(Alpha, Commit, S::HNumWordPart),
    r(Mark, Commit, S::HNumWordPart),
    POP
];

pub(super) fn rules(state: S) -> &'static [Rule] {
    match state {
        S::Base => RULES_BASE,
        S::NumWord => RULES_NUM_WORD,
        S::AsciiWord => RULES_ASCII_WORD,
        S::Word => RULES_WORD,
        S::UInt => RULES_U_INT,
        S::SignedIntFirst => RULES_SIGNED_INT_FIRST,
        S::SignedInt => RULES_SIGNED_INT,
        S::Space => RULES_SPACE,
        S::UDecimalFirst => RULES_U_DECIMAL_FIRST,
        S::UDecimal => RULES_U_DECIMAL,
        S::DecimalFirst => RULES_DECIMAL_FIRST,
        S::Decimal => RULES_DECIMAL,
        S::VerVersion => RULES_VER_VERSION,
        S::SemVerVersion => RULES_SEM_VER_VERSION,
        S::VersionFirst => RULES_VERSION_FIRST,
        S::Version => RULES_VERSION,
        S::MantissaFirst => RULES_MANTISSA_FIRST,
        S::MantissaSign => RULES_MANTISSA_SIGN,
        S::Mantissa => RULES_MANTISSA,
        S::EntityFirst => RULES_ENTITY_FIRST,
        S::Entity => RULES_ENTITY,
        S::EntityNumFirst => RULES_ENTITY_NUM_FIRST,
        S::EntityHexFirst => RULES_ENTITY_HEX_FIRST,
        S::EntityNum => RULES_ENTITY_NUM,
        S::EntityHex => RULES_ENTITY_HEX,
        S::EntityEnd => RULES_ENTITY_END,
        S::TagFirst => RULES_TAG_FIRST,
        S::XmlBegin => RULES_XML_BEGIN,
        S::TagCloseFirst => RULES_TAG_CLOSE_FIRST,
        S::TagName => RULES_TAG_NAME,
        S::TagBeginEnd => RULES_TAG_BEGIN_END,
        S::Tag => RULES_TAG,
        S::TagQuote => RULES_TAG_QUOTE,
        S::TagDQuote => RULES_TAG_D_QUOTE,
        S::TagEscape => RULES_TAG_ESCAPE,
        S::TagEnd => RULES_TAG_END,
        S::CommentFirst => RULES_COMMENT_FIRST,
        S::CommentLast => RULES_COMMENT_LAST,
        S::Comment => RULES_COMMENT,
        S::CloseCommentFirst => RULES_CLOSE_COMMENT_FIRST,
        S::CloseCommentLast => RULES_CLOSE_COMMENT_LAST,
        S::CommentEnd => RULES_COMMENT_END,
        S::HostFirstDomain => RULES_HOST_FIRST_DOMAIN,
        S::HostDomainSecond => RULES_HOST_DOMAIN_SECOND,
        S::HostDomain => RULES_HOST_DOMAIN,
        S::PortFirst => RULES_PORT_FIRST,
        S::Port => RULES_PORT,
        S::HostFirstAN => RULES_HOST_FIRST_AN,
        S::Host => RULES_HOST,
        S::Email => RULES_EMAIL,
        S::FileFirst => RULES_FILE_FIRST,
        S::FileTwiddle => RULES_FILE_TWIDDLE,
        S::PathFirst => RULES_PATH_FIRST,
        S::PathFirstFirst => RULES_PATH_FIRST_FIRST,
        S::PathSecond => RULES_PATH_SECOND,
        S::File => RULES_FILE,
        S::FileNext => RULES_FILE_NEXT,
        S::UrlPathFirst => RULES_URL_PATH_FIRST,
        S::UrlPathStart => RULES_URL_PATH_START,
        S::UrlPath => RULES_URL_PATH,
        S::Furl => RULES_FURL,
        S::ProtocolFirst => RULES_PROTOCOL_FIRST,
        S::ProtocolSecond => RULES_PROTOCOL_SECOND,
        S::ProtocolEnd => RULES_PROTOCOL_END,
        S::HAsciiWordFirst => RULES_H_ASCII_WORD_FIRST,
        S::HAsciiWord => RULES_H_ASCII_WORD,
        S::HWordFirst => RULES_H_WORD_FIRST,
        S::HWord => RULES_H_WORD,
        S::HNumWordFirst => RULES_H_NUM_WORD_FIRST,
        S::HNumWord => RULES_H_NUM_WORD,
        S::HDigitLookahead => RULES_H_DIGIT_LOOKAHEAD,
        S::Hyphen => RULES_HYPHEN,
        S::HyphenHyphen => RULES_HYPHEN_HYPHEN,
        S::HWordPart => RULES_H_WORD_PART,
        S::HAsciiWordPart => RULES_H_ASCII_WORD_PART,
        S::HNumWordPart => RULES_H_NUM_WORD_PART,
        S::HUInt => RULES_HU_INT,
    }
}
