use super::{
    S_FM, S_SP, S_TH_LO, S_TH_UP, S_TM, c_isspace, is_separator_char, lossy, mblen,
};
use pgarbor_common::{PgError, Result, SqlState};

// ---------------------------------------------------------------------------------------------
// Keyword tables
// ---------------------------------------------------------------------------------------------

#[allow(non_camel_case_types, reason = "Dch variants mirror PostgreSQL date/time format keyword casing and underscores (e.g. A_D/ad and PM/pm)")]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Dch {
    A_D,
    A_M,
    AD,
    AM,
    B_C,
    BC,
    CC,
    DayUpper,
    DddUpper,
    DD,
    DY,
    Day,
    Dy,
    D,
    FF1,
    FF2,
    FF3,
    FF4,
    FF5,
    FF6,
    FX,
    HH24,
    HH12,
    HH,
    IdddUpper,
    ID,
    IW,
    IyyyUpper,
    IyyUpper,
    IY,
    I,
    J,
    MI,
    MM,
    MonthUpper,
    MonUpper,
    MS,
    Month,
    Mon,
    OF,
    P_M,
    PM,
    Q,
    RM,
    SsssUpper,
    SS,
    TzhUpper,
    TzmUpper,
    TZ,
    US,
    WW,
    W,
    Y_YYY,
    YyyyUpper,
    YyyUpper,
    YY,
    Y,
    a_d,
    a_m,
    ad,
    am,
    b_c,
    bc,
    day,
    dy,
    month,
    mon,
    p_m,
    pm,
    rm,
    tz,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum DateMode {
    None,
    Gregorian,
    IsoWeek,
}

pub(super) struct DchKw {
    pub(super) name: &'static str,
    pub(super) id: Dch,
    pub(super) is_digit: bool,
    pub(super) mode: DateMode,
}

const fn kw(name: &'static str, id: Dch, is_digit: bool, mode: DateMode) -> DchKw {
    DchKw {
        name,
        id,
        is_digit,
        mode,
    }
}

const M0: DateMode = DateMode::None;
const MG: DateMode = DateMode::Gregorian;
const MI_: DateMode = DateMode::IsoWeek;

/// `DCH_keywords` (order matters: longer keywords of one initial come first).
pub(super) static DCH_KEYWORDS: &[DchKw] = &[
    kw("A.D.", Dch::A_D, false, M0),
    kw("A.M.", Dch::A_M, false, M0),
    kw("AD", Dch::AD, false, M0),
    kw("AM", Dch::AM, false, M0),
    kw("B.C.", Dch::B_C, false, M0),
    kw("BC", Dch::BC, false, M0),
    kw("CC", Dch::CC, true, M0),
    kw("DAY", Dch::DayUpper, false, M0),
    kw("DDD", Dch::DddUpper, true, MG),
    kw("DD", Dch::DD, true, MG),
    kw("DY", Dch::DY, false, M0),
    kw("Day", Dch::Day, false, M0),
    kw("Dy", Dch::Dy, false, M0),
    kw("D", Dch::D, true, MG),
    kw("FF1", Dch::FF1, true, M0),
    kw("FF2", Dch::FF2, true, M0),
    kw("FF3", Dch::FF3, true, M0),
    kw("FF4", Dch::FF4, true, M0),
    kw("FF5", Dch::FF5, true, M0),
    kw("FF6", Dch::FF6, true, M0),
    kw("FX", Dch::FX, false, M0),
    kw("HH24", Dch::HH24, true, M0),
    kw("HH12", Dch::HH12, true, M0),
    kw("HH", Dch::HH, true, M0),
    kw("IDDD", Dch::IdddUpper, true, MI_),
    kw("ID", Dch::ID, true, MI_),
    kw("IW", Dch::IW, true, MI_),
    kw("IYYY", Dch::IyyyUpper, true, MI_),
    kw("IYY", Dch::IyyUpper, true, MI_),
    kw("IY", Dch::IY, true, MI_),
    kw("I", Dch::I, true, MI_),
    kw("J", Dch::J, true, M0),
    kw("MI", Dch::MI, true, M0),
    kw("MM", Dch::MM, true, MG),
    kw("MONTH", Dch::MonthUpper, false, MG),
    kw("MON", Dch::MonUpper, false, MG),
    kw("MS", Dch::MS, true, M0),
    kw("Month", Dch::Month, false, MG),
    kw("Mon", Dch::Mon, false, MG),
    kw("OF", Dch::OF, false, M0),
    kw("P.M.", Dch::P_M, false, M0),
    kw("PM", Dch::PM, false, M0),
    kw("Q", Dch::Q, true, M0),
    kw("RM", Dch::RM, false, MG),
    kw("SSSSS", Dch::SsssUpper, true, M0),
    kw("SSSS", Dch::SsssUpper, true, M0),
    kw("SS", Dch::SS, true, M0),
    kw("TZH", Dch::TzhUpper, false, M0),
    kw("TZM", Dch::TzmUpper, true, M0),
    kw("TZ", Dch::TZ, false, M0),
    kw("US", Dch::US, true, M0),
    kw("WW", Dch::WW, true, MG),
    kw("W", Dch::W, true, MG),
    kw("Y,YYY", Dch::Y_YYY, true, MG),
    kw("YYYY", Dch::YyyyUpper, true, MG),
    kw("YYY", Dch::YyyUpper, true, MG),
    kw("YY", Dch::YY, true, MG),
    kw("Y", Dch::Y, true, MG),
    kw("a.d.", Dch::a_d, false, M0),
    kw("a.m.", Dch::a_m, false, M0),
    kw("ad", Dch::ad, false, M0),
    kw("am", Dch::am, false, M0),
    kw("b.c.", Dch::b_c, false, M0),
    kw("bc", Dch::bc, false, M0),
    kw("cc", Dch::CC, true, M0),
    kw("day", Dch::day, false, M0),
    kw("ddd", Dch::DddUpper, true, MG),
    kw("dd", Dch::DD, true, MG),
    kw("dy", Dch::dy, false, M0),
    kw("d", Dch::D, true, MG),
    kw("ff1", Dch::FF1, true, M0),
    kw("ff2", Dch::FF2, true, M0),
    kw("ff3", Dch::FF3, true, M0),
    kw("ff4", Dch::FF4, true, M0),
    kw("ff5", Dch::FF5, true, M0),
    kw("ff6", Dch::FF6, true, M0),
    kw("fx", Dch::FX, false, M0),
    kw("hh24", Dch::HH24, true, M0),
    kw("hh12", Dch::HH12, true, M0),
    kw("hh", Dch::HH, true, M0),
    kw("iddd", Dch::IdddUpper, true, MI_),
    kw("id", Dch::ID, true, MI_),
    kw("iw", Dch::IW, true, MI_),
    kw("iyyy", Dch::IyyyUpper, true, MI_),
    kw("iyy", Dch::IyyUpper, true, MI_),
    kw("iy", Dch::IY, true, MI_),
    kw("i", Dch::I, true, MI_),
    kw("j", Dch::J, true, M0),
    kw("mi", Dch::MI, true, M0),
    kw("mm", Dch::MM, true, MG),
    kw("month", Dch::month, false, MG),
    kw("mon", Dch::mon, false, MG),
    kw("ms", Dch::MS, true, M0),
    kw("of", Dch::OF, false, M0),
    kw("p.m.", Dch::p_m, false, M0),
    kw("pm", Dch::pm, false, M0),
    kw("q", Dch::Q, true, M0),
    kw("rm", Dch::rm, false, MG),
    kw("sssss", Dch::SsssUpper, true, M0),
    kw("ssss", Dch::SsssUpper, true, M0),
    kw("ss", Dch::SS, true, M0),
    kw("tzh", Dch::TzhUpper, false, M0),
    kw("tzm", Dch::TzmUpper, true, M0),
    kw("tz", Dch::tz, false, M0),
    kw("us", Dch::US, true, M0),
    kw("ww", Dch::WW, true, MG),
    kw("w", Dch::W, true, MG),
    kw("y,yyy", Dch::Y_YYY, true, MG),
    kw("yyyy", Dch::YyyyUpper, true, MG),
    kw("yyy", Dch::YyyUpper, true, MG),
    kw("yy", Dch::YY, true, MG),
    kw("y", Dch::Y, true, MG),
];

#[allow(non_camel_case_types, reason = "NumId variants preserve PostgreSQL number format keyword casing (RN/TH vs rn/th)")]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum NumId {
    Comma,
    Dec,
    N0,
    N9,
    B,
    C,
    D,
    E,
    FM,
    G,
    L,
    MI,
    PL,
    PR,
    RN,
    SG,
    SP,
    S,
    TH,
    V,
    rn,
    th,
}

pub(super) struct NumKw {
    pub(super) name: &'static str,
    pub(super) id: NumId,
}

/// `NUM_keywords`.
pub(super) static NUM_KEYWORDS: &[NumKw] = &[
    NumKw {
        name: ",",
        id: NumId::Comma,
    },
    NumKw {
        name: ".",
        id: NumId::Dec,
    },
    NumKw {
        name: "0",
        id: NumId::N0,
    },
    NumKw {
        name: "9",
        id: NumId::N9,
    },
    NumKw {
        name: "B",
        id: NumId::B,
    },
    NumKw {
        name: "C",
        id: NumId::C,
    },
    NumKw {
        name: "D",
        id: NumId::D,
    },
    NumKw {
        name: "EEEE",
        id: NumId::E,
    },
    NumKw {
        name: "FM",
        id: NumId::FM,
    },
    NumKw {
        name: "G",
        id: NumId::G,
    },
    NumKw {
        name: "L",
        id: NumId::L,
    },
    NumKw {
        name: "MI",
        id: NumId::MI,
    },
    NumKw {
        name: "PL",
        id: NumId::PL,
    },
    NumKw {
        name: "PR",
        id: NumId::PR,
    },
    NumKw {
        name: "RN",
        id: NumId::RN,
    },
    NumKw {
        name: "SG",
        id: NumId::SG,
    },
    NumKw {
        name: "SP",
        id: NumId::SP,
    },
    NumKw {
        name: "S",
        id: NumId::S,
    },
    NumKw {
        name: "TH",
        id: NumId::TH,
    },
    NumKw {
        name: "V",
        id: NumId::V,
    },
    NumKw {
        name: "b",
        id: NumId::B,
    },
    NumKw {
        name: "c",
        id: NumId::C,
    },
    NumKw {
        name: "d",
        id: NumId::D,
    },
    NumKw {
        name: "eeee",
        id: NumId::E,
    },
    NumKw {
        name: "fm",
        id: NumId::FM,
    },
    NumKw {
        name: "g",
        id: NumId::G,
    },
    NumKw {
        name: "l",
        id: NumId::L,
    },
    NumKw {
        name: "mi",
        id: NumId::MI,
    },
    NumKw {
        name: "pl",
        id: NumId::PL,
    },
    NumKw {
        name: "pr",
        id: NumId::PR,
    },
    NumKw {
        name: "rn",
        id: NumId::rn,
    },
    NumKw {
        name: "sg",
        id: NumId::SG,
    },
    NumKw {
        name: "sp",
        id: NumId::SP,
    },
    NumKw {
        name: "s",
        id: NumId::S,
    },
    NumKw {
        name: "th",
        id: NumId::th,
    },
    NumKw {
        name: "v",
        id: NumId::V,
    },
];

// ---------------------------------------------------------------------------------------------
// Format-string parser (`parse_format`)
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum LitKind {
    Char,
    Separator,
    Space,
}

#[derive(Clone, Debug)]
pub(super) enum Node {
    /// Keyword node: index into `DCH_KEYWORDS` / `NUM_KEYWORDS` plus suffix bits.
    Action { key: usize, suffix: u8 },
    /// Literal text (one character).
    Lit { kind: LitKind, text: String },
}

fn find_dch_keyword(rest: &[u8]) -> Option<usize> {
    DCH_KEYWORDS
        .iter()
        .position(|k| rest.starts_with(k.name.as_bytes()))
}

fn find_num_keyword(rest: &[u8]) -> Option<usize> {
    NUM_KEYWORDS
        .iter()
        .position(|k| rest.starts_with(k.name.as_bytes()))
}

/// `suff_search` over the DCH suffix table; `prefix` selects the prefix (FM, TM) or postfix (TH, SP) kind.
fn suff_search(rest: &[u8], prefix: bool) -> Option<(u8, usize)> {
    const SUFFIXES: [(&str, u8, bool); 7] = [
        ("FM", S_FM, true),
        ("fm", S_FM, true),
        ("TM", S_TM, true),
        ("tm", S_TM, true),
        ("TH", S_TH_UP, false),
        ("th", S_TH_LO, false),
        ("SP", S_SP, false),
    ];
    for (name, bit, is_prefix) in SUFFIXES.iter() {
        if *is_prefix == prefix && rest.starts_with(name.as_bytes()) {
            return Some((*bit, name.len()));
        }
    }
    None
}

/// Port of `parse_format`. `dch` selects the datetime tables (with FM/TM/TH/SP suffixes), otherwise
/// the number tables; `prep` is invoked for each keyword of a number picture (`NUMDesc_prepare`).
pub(super) fn parse_format(
    fmt: &str,
    dch: bool,
    std: bool,
    prep: &mut dyn FnMut(usize) -> Result<()>,
) -> Result<Vec<Node>> {
    let b = fmt.as_bytes();
    let mut i = 0usize;
    let mut nodes: Vec<Node> = Vec::with_capacity(b.len());
    while i < b.len() {
        let mut suffix = 0u8;
        if dch
            && let Some((bit, len)) = suff_search(&b[i..], true) {
                suffix |= bit;
                i += len;
            }
        let key = if i < b.len() {
            if dch {
                find_dch_keyword(&b[i..])
            } else {
                find_num_keyword(&b[i..])
            }
        } else {
            None
        };
        if let Some(k) = key {
            let klen = if dch {
                DCH_KEYWORDS[k].name.len()
            } else {
                NUM_KEYWORDS[k].name.len()
            };
            i += klen;
            if !dch {
                prep(k)?;
            }
            if dch && i < b.len()
                && let Some((bit, len)) = suff_search(&b[i..], false) {
                    suffix |= bit;
                    i += len;
                }
            nodes.push(Node::Action { key: k, suffix });
        } else if i < b.len() {
            if b[i] == b'"' {
                // Double-quoted literal string.
                i += 1;
                while i < b.len() {
                    if b[i] == b'"' {
                        i += 1;
                        break;
                    }
                    if b[i] == b'\\' && i + 1 < b.len() {
                        i += 1;
                    }
                    let chlen = mblen(b, i);
                    nodes.push(Node::Lit {
                        kind: LitKind::Char,
                        text: lossy(&b[i..i + chlen]),
                    });
                    i += chlen;
                }
            } else {
                // Outside quotes a backslash is only special in front of a double quote.
                if b[i] == b'\\' && i + 1 < b.len() && b[i + 1] == b'"' {
                    i += 1;
                }
                let chlen = mblen(b, i);
                // Standard mode takes only these unquoted separators.
                if std && !b"-./,':; ".contains(&b[i]) {
                    let msg = format!("invalid datetime format separator: \"{}\"", lossy(&b[i..i + chlen]));
                    return Err(PgError::new(SqlState::INVALID_DATETIME_FORMAT, msg));
                }
                let kind = if dch && is_separator_char(b[i]) {
                    LitKind::Separator
                } else if c_isspace(b[i]) {
                    LitKind::Space
                } else {
                    LitKind::Char
                };
                nodes.push(Node::Lit {
                    kind,
                    text: lossy(&b[i..i + chlen]),
                });
                i += chlen;
            }
        }
    }
    Ok(nodes)
}

pub(super) fn parse_dch_format(fmt: &str) -> Result<Vec<Node>> {
    parse_format(fmt, true, false, &mut |_| Ok(()))
}
