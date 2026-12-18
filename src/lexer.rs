//! Lexer: memecah teks SQL menjadi token.

#[derive(Debug, Clone, PartialEq)]
pub enum Token {
    Ident(String),       // identifier/keyword tanpa kutip (sudah lowercase)
    QuotedIdent(String), // "Nama Kolom"
    Number(String),
    Str(String),
    Param(usize), // $1, $2, ...
    Comma,
    LParen,
    RParen,
    Semicolon,
    Star,
    Plus,
    Minus,
    Slash,
    Percent,
    Eq,
    Neq,
    Lt,
    Gt,
    Le,
    Ge,
    Dot,
    Concat,
    DoubleColon,
}

pub fn tokenize(src: &str) -> Result<Vec<Token>, String> {
    tokenize_dialect(src, false)
}

/// `mysql = true`: backslash di dalam '...' adalah escape (perilaku default MySQL),
/// `||` berarti OR, `#` memulai komentar, dan `?` adalah placeholder.
pub fn tokenize_dialect(src: &str, mysql: bool) -> Result<Vec<Token>, String> {
    let chars: Vec<char> = src.chars().collect();
    let n = chars.len();
    let mut i = 0;
    let mut out = Vec::new();
    let mut qmarks = 0usize;
    while i < n {
        let c = chars[i];
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        if c == '#' && mysql {
            while i < n && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }
        // E'...' : string dengan escape backslash (PostgreSQL)
        if (c == 'e' || c == 'E') && i + 1 < n && chars[i + 1] == '\'' {
            i += 2;
            let (s, ni) = read_escaped(&chars, i)?;
            i = ni;
            out.push(Token::Str(s));
            continue;
        }
        if c == '\'' && mysql {
            let (s, ni) = read_escaped(&chars, i + 1)?;
            i = ni;
            out.push(Token::Str(s));
            continue;
        }
        if c == '`' {
            i += 1;
            let mut s = String::new();
            loop {
                if i >= n {
                    return Err("identifier `...` tidak ditutup".into());
                }
                if chars[i] == '`' {
                    if i + 1 < n && chars[i + 1] == '`' {
                        s.push('`');
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                s.push(chars[i]);
                i += 1;
            }
            // MySQL: nama kolom/tabel tidak peka huruf besar-kecil
            out.push(Token::QuotedIdent(if mysql { s.to_lowercase() } else { s }));
            continue;
        }
        if c == '"' && mysql {
            // MySQL (tanpa ANSI_QUOTES): "..." adalah string
            let mut s = String::new();
            let mut j = i + 1;
            loop {
                if j >= n {
                    return Err("string tidak ditutup".into());
                }
                let ch = chars[j];
                if ch == '\\' && j + 1 < n {
                    let e = chars[j + 1];
                    s.push(match e { 'n' => '\n', 't' => '\t', 'r' => '\r', '0' => '\0', 'Z' => '\x1a', 'b' => '\x08', o => o });
                    j += 2;
                    continue;
                }
                if ch == '"' {
                    if j + 1 < n && chars[j + 1] == '"' {
                        s.push('"');
                        j += 2;
                        continue;
                    }
                    j += 1;
                    break;
                }
                s.push(ch);
                j += 1;
            }
            i = j;
            out.push(Token::Str(s));
            continue;
        }
        if c == '@' {
            // @@variabel sistem, @variabel user, atau 'user'@'host'
            let mut j = i + 1;
            let mut name = String::from("@");
            if j < n && chars[j] == '@' {
                name.push('@');
                j += 1;
            }
            if j < n && (chars[j] == '\'' || chars[j] == '"' || chars[j] == '`') {
                let q = chars[j];
                j += 1;
                while j < n && chars[j] != q {
                    name.push(chars[j]);
                    j += 1;
                }
                j += 1;
            } else {
                while j < n && (chars[j].is_alphanumeric() || chars[j] == '_' || chars[j] == '.' || chars[j] == '%') {
                    name.push(chars[j]);
                    j += 1;
                }
            }
            i = j;
            out.push(Token::Ident(name.to_lowercase()));
            continue;
        }
        if c == '?' && mysql {
            qmarks += 1;
            out.push(Token::Param(qmarks));
            i += 1;
            continue;
        }
        // komentar
        if c == '-' && i + 1 < n && chars[i + 1] == '-' {
            while i < n && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }
        if c == '/' && i + 1 < n && chars[i + 1] == '*' {
            i += 2;
            while i + 1 < n && !(chars[i] == '*' && chars[i + 1] == '/') {
                i += 1;
            }
            i += 2;
            continue;
        }
        if c.is_alphabetic() || c == '_' {
            let start = i;
            while i < n && (chars[i].is_alphanumeric() || chars[i] == '_' || chars[i] == '$') {
                i += 1;
            }
            let s: String = chars[start..i].iter().collect();
            out.push(Token::Ident(s.to_lowercase()));
            continue;
        }
        if c.is_ascii_digit() || (c == '.' && i + 1 < n && chars[i + 1].is_ascii_digit()) {
            let start = i;
            while i < n && (chars[i].is_ascii_digit() || chars[i] == '.') {
                i += 1;
            }
            if i < n && (chars[i] == 'e' || chars[i] == 'E') {
                let save = i;
                i += 1;
                if i < n && (chars[i] == '+' || chars[i] == '-') {
                    i += 1;
                }
                if i < n && chars[i].is_ascii_digit() {
                    while i < n && chars[i].is_ascii_digit() {
                        i += 1;
                    }
                } else {
                    i = save;
                }
            }
            out.push(Token::Number(chars[start..i].iter().collect()));
            continue;
        }
        let next = if i + 1 < n { Some(chars[i + 1]) } else { None };
        match c {
            '\'' | '"' => {
                let quote = c;
                i += 1;
                let mut s = String::new();
                loop {
                    if i >= n {
                        return Err("string/identifier tidak ditutup".into());
                    }
                    if chars[i] == quote {
                        if i + 1 < n && chars[i + 1] == quote {
                            s.push(quote);
                            i += 2;
                            continue;
                        }
                        i += 1;
                        break;
                    }
                    s.push(chars[i]);
                    i += 1;
                }
                out.push(if quote == '\'' {
                    Token::Str(s)
                } else {
                    Token::QuotedIdent(s)
                });
                continue;
            }
            '$' => {
                let start = i + 1;
                i += 1;
                while i < n && chars[i].is_ascii_digit() {
                    i += 1;
                }
                let s: String = chars[start..i].iter().collect();
                let num: usize = s
                    .parse()
                    .map_err(|_| "parameter $ tidak valid".to_string())?;
                if num == 0 {
                    return Err("parameter $0 tidak valid".into());
                }
                out.push(Token::Param(num));
                continue;
            }
            ',' => out.push(Token::Comma),
            '(' => out.push(Token::LParen),
            ')' => out.push(Token::RParen),
            ';' => out.push(Token::Semicolon),
            '*' => out.push(Token::Star),
            '+' => out.push(Token::Plus),
            '-' => out.push(Token::Minus),
            '/' => out.push(Token::Slash),
            '%' => out.push(Token::Percent),
            '.' => out.push(Token::Dot),
            '=' => out.push(Token::Eq),
            '<' => match next {
                Some('=') => {
                    out.push(Token::Le);
                    i += 1;
                }
                Some('>') => {
                    out.push(Token::Neq);
                    i += 1;
                }
                _ => out.push(Token::Lt),
            },
            '>' => {
                if next == Some('=') {
                    out.push(Token::Ge);
                    i += 1;
                } else {
                    out.push(Token::Gt);
                }
            }
            '!' if next == Some('=') => {
                out.push(Token::Neq);
                i += 1;
            }
            '|' if next == Some('|') => {
                out.push(if mysql { Token::Ident("or".into()) } else { Token::Concat });
                i += 1;
            }
            '&' if next == Some('&') && mysql => {
                out.push(Token::Ident("and".into()));
                i += 1;
            }
            ':' if next == Some(':') => {
                out.push(Token::DoubleColon);
                i += 1;
            }
            _ => return Err(format!("karakter tidak dikenal '{}'", c)),
        }
        i += 1;
    }
    Ok(out)
}

/// Baca string berescape backslash mulai dari `i` (setelah kutip pembuka).
fn read_escaped(chars: &[char], mut i: usize) -> Result<(String, usize), String> {
    let n = chars.len();
    let mut s = String::new();
    loop {
        if i >= n {
            return Err("string tidak ditutup".into());
        }
        match chars[i] {
            '\\' if i + 1 < n => {
                let e = chars[i + 1];
                s.push(match e {
                    'n' => '\n',
                    't' => '\t',
                    'r' => '\r',
                    '0' => '\0',
                    'b' => '\u{8}',
                    'Z' => '\u{1a}',
                    other => other,
                });
                i += 2;
            }
            '\'' if i + 1 < n && chars[i + 1] == '\'' => {
                s.push('\'');
                i += 2;
            }
            '\'' => return Ok((s, i + 1)),
            ch => {
                s.push(ch);
                i += 1;
            }
        }
    }
}
