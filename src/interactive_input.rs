//! Framing checks for the local DEV interactive input path.
use crate::broker_wire::lower_hex_id;

const MAX_INPUT_BYTES: usize = 1024;
const MAX_EXPRESSION_NODES: usize = 32;
const MAX_PARENTHESIS_DEPTH: usize = 200;
const INVALID_EXPRESSION: &str = "InvalidNumericExpression";

/// Carries an exact line after framing checks only. The numeric Python
/// grammar, session ownership and one-shot Owner approval are separate
/// requirements. This value cannot send input.
pub struct InputEnvelope<'a> {
    session_id: &'a str,
    input_id: &'a str,
    line: &'a str,
}

impl<'a> InputEnvelope<'a> {
    pub fn check(session_id: &'a str, input_id: &'a str, line: &'a str) -> Result<Self, &'static str> {
        if !lower_hex_id(session_id, 48) || !lower_hex_id(input_id, 32) {
            return Err("InvalidInputIdentity");
        }
        let body = line.strip_suffix('\n').ok_or("InvalidInputLine")?;
        // Retain the ASCII wire restriction independently of the grammar check.
        if body.is_empty() || line.len() > MAX_INPUT_BYTES || !body.is_ascii()
            || body.bytes().any(|byte| byte.is_ascii_control())
        {
            return Err("InvalidInputLine");
        }
        Ok(Self { session_id, input_id, line })
    }

    pub fn session_id(&self) -> &str { self.session_id }
    pub fn input_id(&self) -> &str { self.input_id }
    pub fn bytes(&self) -> &[u8] { self.line.as_bytes() }

    /// Classify the line without evaluating it or granting a session permission.
    pub fn check_numeric(&self) -> Result<(), &'static str> {
        let body = self.line.strip_suffix('\n').ok_or(INVALID_EXPRESSION)?;
        if body.starts_with(' ') {
            return Err(INVALID_EXPRESSION);
        }
        let body = body.split_once('#').map_or(body, |(expression, _)| expression);
        let mut parser = NumericParser { input: body.as_bytes(), pos: 0, nodes: 0, depth: 0 };
        let expression = parser.expression()?;
        parser.take(b';');
        parser.skip_spaces();
        if parser.pos != parser.input.len() || expression == Expression::PrintName {
            return Err(INVALID_EXPRESSION);
        }
        Ok(())
    }
}

type ParseResult<T> = Result<T, &'static str>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Expression { Numeric, PrintName, PrintCall }

struct NumericParser<'a> {
    input: &'a [u8],
    pos: usize,
    nodes: usize,
    depth: usize,
}

impl NumericParser<'_> {
    fn byte(&self) -> Option<u8> { self.input.get(self.pos).copied() }

    fn skip_spaces(&mut self) {
        while self.byte() == Some(b' ') {
            self.pos += 1;
        }
    }

    fn take(&mut self, token: u8) -> bool {
        self.skip_spaces();
        if self.byte() == Some(token) {
            self.pos += 1;
            return true;
        }
        false
    }

    fn count(&mut self, nodes: usize) -> ParseResult<()> {
        self.nodes += nodes;
        if self.nodes > MAX_EXPRESSION_NODES {
            return Err(INVALID_EXPRESSION);
        }
        Ok(())
    }

    // All admitted infix operators have the same AST-node cost. Their
    // precedence affects evaluation, which this grammar checker never does.
    fn expression(&mut self) -> ParseResult<Expression> {
        let mut left = self.factor()?;
        loop {
            self.skip_spaces();
            let Some(op @ (b'+' | b'-' | b'*' | b'/' | b'%')) = self.byte() else {
                return Ok(left);
            };
            self.pos += 1;
            if op == b'/' && self.byte() == Some(b'/') {
                self.pos += 1;
            }
            self.count(2)?;
            let right = self.factor()?;
            if left != Expression::Numeric || right != Expression::Numeric {
                return Err(INVALID_EXPRESSION);
            }
            left = Expression::Numeric;
        }
    }

    fn factor(&mut self) -> ParseResult<Expression> {
        self.skip_spaces();
        let mut signed = false;
        while matches!(self.byte(), Some(b'+' | b'-')) {
            self.pos += 1;
            self.count(2)?;
            signed = true;
            self.skip_spaces();
        }
        let mut value = if self.take(b'(') {
            self.group(false)?
        } else if self.input[self.pos..].starts_with(b"print") {
            self.pos += 5;
            Expression::PrintName
        } else {
            self.number()?;
            self.count(1)?;
            Expression::Numeric
        };
        if self.take(b'(') {
            if value != Expression::PrintName || self.group(true)? != Expression::Numeric {
                return Err(INVALID_EXPRESSION);
            }
            value = Expression::PrintCall;
        }
        if signed && value != Expression::Numeric {
            return Err(INVALID_EXPRESSION);
        }
        Ok(value)
    }

    fn group(&mut self, argument: bool) -> ParseResult<Expression> {
        self.depth += 1;
        if self.depth > MAX_PARENTHESIS_DEPTH {
            return Err(INVALID_EXPRESSION);
        }
        let result = self.expression()?;
        if argument {
            self.take(b',');
        }
        if !self.take(b')') {
            return Err(INVALID_EXPRESSION);
        }
        self.depth -= 1;
        Ok(result)
    }

    fn digits(&mut self, base: u32) -> ParseResult<usize> {
        let mut count = 0;
        while self.byte().is_some_and(|byte| char::from(byte).is_digit(base)) {
            self.pos += 1;
            count += 1;
            if self.byte() == Some(b'_') {
                self.pos += 1;
                if !self.byte().is_some_and(|byte| char::from(byte).is_digit(base)) {
                    return Err(INVALID_EXPRESSION);
                }
            }
        }
        Ok(count)
    }

    fn number(&mut self) -> ParseResult<()> {
        let start = self.pos;
        let prefix = self.input.get(start..start + 2);
        let base = match prefix {
            Some(b"0b" | b"0B") => Some(2),
            Some(b"0o" | b"0O") => Some(8),
            Some(b"0x" | b"0X") => Some(16),
            _ => None,
        };
        if let Some(base) = base {
            self.pos += 2;
            if self.byte() == Some(b'_') {
                self.pos += 1;
            }
            let digits_start = self.pos;
            if self.digits(base)? == 0 {
                return Err(INVALID_EXPRESSION);
            }
            let mut value = 0;
            for byte in self.input[digits_start..self.pos].iter().copied().filter(|&b| b != b'_') {
                value = value * base + char::from(byte).to_digit(base).ok_or(INVALID_EXPRESSION)?;
                if value > 1_000_000 {
                    return Err(INVALID_EXPRESSION);
                }
            }
            return Ok(());
        }

        let mut digits = self.digits(10)?;
        let mut float = self.byte() == Some(b'.');
        if float {
            self.pos += 1;
            digits += self.digits(10)?;
        }
        if digits == 0 {
            return Err(INVALID_EXPRESSION);
        }
        if matches!(self.byte(), Some(b'e' | b'E')) {
            float = true;
            self.pos += 1;
            if matches!(self.byte(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if self.digits(10)? == 0 {
                return Err(INVALID_EXPRESSION);
            }
        }
        let literal: String = self.input[start..self.pos].iter().copied()
            .filter(|&byte| byte != b'_').map(char::from).collect();
        if !float && literal.starts_with('0') && literal.bytes().any(|byte| byte != b'0') {
            return Err(INVALID_EXPRESSION);
        }
        let value = literal.parse::<f64>().map_err(|_| INVALID_EXPRESSION)?;
        if !(0.0..=1_000_000.0).contains(&value) {
            return Err(INVALID_EXPRESSION);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SESSION: &str = "333333333333333333333333333333333333333333333333";
    const INPUT: &str = "aa000000000000000000000000000000";

    #[test]
    fn numeric_grammar_preserves_python_forms_without_evaluating() {
        for line in [
            "0/0\n", "print(0x_FF + 0b_1,)\n", "((print))(.5e-2 // +.1)\n",
            "1_000_000; # allowed comment\n", "00_0 - 01.e0\n",
        ] {
            assert!(InputEnvelope::check(SESSION, INPUT, line).unwrap().check_numeric().is_ok(), "{line:?}");
        }
        for line in [
            "1;2\n", "1**2\n", "1_000_001\n", "1e309\n", "print(True)\n",
            "print(1, 2)\n", "print(value=1)\n", "print(1)+2\n", " (1)\n",
            "1 / / 2\n", "010\n", "0x__1\n",
        ] {
            assert_eq!(
                InputEnvelope::check(SESSION, INPUT, line).unwrap().check_numeric(),
                Err(super::INVALID_EXPRESSION),
                "{line:?}",
            );
        }
    }

    #[test]
    fn counts_expression_nodes_and_bounds_delimiter_depth() {
        let parse = |line| InputEnvelope::check(SESSION, INPUT, line).unwrap().check_numeric();
        let chain = format!("print({}1)\n", "1+".repeat(10));
        assert!(parse(&chain).is_ok());
        let too_many_nodes = format!("{}1\n", "1+".repeat(11));
        assert!(parse(&too_many_nodes).is_err());
        let nested = format!("{}1{}\n", "(".repeat(200), ")".repeat(200));
        assert!(parse(&nested).is_ok());
        let too_deep = format!("{}1{}\n", "(".repeat(201), ")".repeat(201));
        assert!(parse(&too_deep).is_err());
    }

    #[test]
    fn identity_is_exact_and_bytes_are_not_normalized() {
        let envelope = InputEnvelope::check(SESSION, INPUT, "print(1 + 2)\n").unwrap();
        assert_eq!(envelope.session_id(), SESSION);
        assert_eq!(envelope.input_id(), INPUT);
        assert_eq!(envelope.bytes(), b"print(1 + 2)\n");
        for (session, input) in [(INPUT, INPUT), (SESSION, SESSION), (SESSION, &INPUT.to_uppercase())] {
            assert!(matches!(InputEnvelope::check(session, input, "1\n"), Err("InvalidInputIdentity")));
        }
    }

    #[test]
    fn size_and_one_lf_end_are_checked_before_numeric_validation() {
        let exact = format!("{}1\n", " ".repeat(MAX_INPUT_BYTES - 2));
        assert_eq!(InputEnvelope::check(SESSION, INPUT, &exact).unwrap().bytes().len(), MAX_INPUT_BYTES);
        let over = format!(" {exact}");
        for invalid in ["", "\n", "1", "1\n2\n", "1\r\n", "1\t\n", "1\0\n", "\u{65e5}\n", &over] {
            assert!(matches!(InputEnvelope::check(SESSION, INPUT, invalid), Err("InvalidInputLine")));
        }
    }
}
