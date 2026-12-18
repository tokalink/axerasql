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
    let chars: Vec<char> = src.chars().collect();
    let n = chars.len();
    let mut i = 0;
    let mut out = Vec::new();
    while i < n {
        let c = chars[i];
        if c.is_whitespace() {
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
                out.push(Token::Concat);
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
