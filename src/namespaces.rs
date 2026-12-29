//! Простори імен модулів: `import "lib/math.obh" as m` → `m.add(1, 2)`, `m.Point(1, 2)`, тип `m.Point`.
//!
//! Реалізація на рівні токенів (до розбору):
//!  * у файлі-модулі кожне ім'я верхнього рівня (`fn`, `struct`, `enum`, `interface`, `const`)
//!    перейменовується на `alias::ім'я` (`main` не чіпаємо);
//!  * у файлі, що імпортує, послідовність `alias . Ім'я` стає одним ідентифікатором `alias::Ім'я`.
//! Оскільки `private`-перевірка працює за іменами, вона діє й між просторами імен.
//!
//! Обмеження: локальна змінна/параметр, що збігається з іменем верхнього рівня свого модуля
//! (або з псевдонімом), затіняє його лише частково — такого уникайте.

use crate::lexer::{Tok, Token};
use std::collections::HashSet;

/// Псевдоніми, оголошені через `import "…" as ім'я`.
pub fn aliases(tokens: &[Tok]) -> HashSet<String> {
    let mut out = HashSet::new();
    for w in tokens.windows(4) {
        if let (Token::Import, Token::StringLit(_), Token::Ident(a), Token::Ident(n)) =
            (&w[0].kind, &w[1].kind, &w[2].kind, &w[3].kind)
        {
            if a == "as" { out.insert(n.clone()); }
        }
    }
    out
}

/// `alias . Name` → `alias::Name` для всіх псевдонімів, оголошених у цьому ж файлі.
pub fn rewrite_uses(tokens: Vec<Tok>) -> Vec<Tok> {
    let al = aliases(&tokens);
    if al.is_empty() { return tokens; }
    let mut out: Vec<Tok> = Vec::with_capacity(tokens.len());
    let mut i = 0;
    while i < tokens.len() {
        if let Token::Ident(a) = &tokens[i].kind {
            let after_dot = matches!(out.last().map(|t| &t.kind), Some(Token::Dot));
            // Саме оголошення `as m` не чіпаємо.
            let in_decl = matches!(out.last().map(|t| &t.kind), Some(Token::Ident(p)) if p == "as")
                && out.len() >= 2 && matches!(out[out.len() - 2].kind, Token::StringLit(_));
            if al.contains(a) && !after_dot && !in_decl {
                if let (Some(Token::Dot), Some(Token::Ident(n))) =
                    (tokens.get(i + 1).map(|t| &t.kind), tokens.get(i + 2).map(|t| &t.kind))
                {
                    out.push(Tok { kind: Token::Ident(format!("{}::{}", a, n)), span: tokens[i].span.clone() });
                    i += 3;
                    continue;
                }
            }
        }
        out.push(tokens[i].clone());
        i += 1;
    }
    out
}

/// Додає префікс `alias::` до всіх імен верхнього рівня модуля.
pub fn prefix_module(tokens: Vec<Tok>, alias: &str) -> Vec<Tok> {
    // 1. Збираємо оголошені імена (на глибині фігурних дужок 0).
    let mut declared: HashSet<String> = HashSet::new();
    let mut depth = 0i32;
    for (i, t) in tokens.iter().enumerate() {
        match &t.kind {
            Token::LBrace => depth += 1,
            Token::RBrace => depth -= 1,
            Token::Fn | Token::Struct | Token::Enum | Token::Interface | Token::Const if depth == 0 => {
                if let Some(Token::Ident(n)) = tokens.get(i + 1).map(|t| &t.kind) {
                    let is_method = matches!(tokens.get(i + 2).map(|t| &t.kind), Some(Token::Dot));
                    if !is_method && n != "main" { declared.insert(n.clone()); }
                }
            }
            _ => {}
        }
    }
    // 2. Перейменовуємо.
    let mut out: Vec<Tok> = Vec::with_capacity(tokens.len());
    for (i, t) in tokens.iter().enumerate() {
        if let Token::Ident(n) = &t.kind {
            if declared.contains(n) {
                let prev = if i > 0 { Some(&tokens[i - 1].kind) } else { None };
                let next = tokens.get(i + 1).map(|t| &t.kind);
                let after_dot = matches!(prev, Some(Token::Dot));
                let is_decl = matches!(prev, Some(Token::Fn | Token::Struct | Token::Enum | Token::Interface | Token::Const));
                // `name: Type` (параметр/поле/ключ) — не посилання на ім'я модуля.
                let is_label = matches!(next, Some(Token::Colon)) && !is_decl;
                if !after_dot && !is_label {
                    out.push(Tok { kind: Token::Ident(format!("{}::{}", alias, n)), span: t.span.clone() });
                    continue;
                }
            }
        }
        out.push(t.clone());
    }
    out
}
