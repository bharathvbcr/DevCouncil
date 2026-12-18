package workflow

import (
	"fmt"
	"strings"
)

type exprTokenKind int

const (
	tokEOF exprTokenKind = iota
	tokBool
	tokString
	tokIdent
	tokEq
	tokNeq
	tokAnd
	tokOr
	tokNot
	tokLParen
	tokRParen
)

type exprToken struct {
	kind    exprTokenKind
	text    string
	boolVal bool
	pos     int
}

type exprValKind int

const (
	valBool exprValKind = iota
	valString
)

type exprValue struct {
	kind    exprValKind
	boolVal bool
	strVal  string
}

func (v exprValue) asString() string {
	if v.kind == valBool {
		if v.boolVal {
			return "true"
		}
		return "false"
	}
	return v.strVal
}

// evalCondition parses and evaluates a boolean condition expression using a
// strict recursive-descent parser. It is pure and side-effect free and fails
// closed on empty input, unresolved {{...}} placeholders, unsupported
// operators, syntax errors, or non-boolean top-level/logical operands.
func evalCondition(cond string) (bool, error) {
	trimmed := strings.TrimSpace(cond)
	if trimmed == "" {
		return false, fmt.Errorf("condition expression is empty")
	}
	if strings.Contains(trimmed, "{{") || strings.Contains(trimmed, "}}") {
		return false, fmt.Errorf("unresolved placeholder in condition: %q", trimmed)
	}

	tokens, err := lexCondition(trimmed)
	if err != nil {
		return false, err
	}

	p := &exprParser{tokens: tokens}
	val, err := p.parseOr()
	if err != nil {
		return false, err
	}
	if tok := p.peek(); tok.kind != tokEOF {
		return false, fmt.Errorf("unexpected token %q at position %d", tok.text, tok.pos)
	}
	if val.kind != valBool {
		return false, fmt.Errorf("condition must evaluate to a boolean, got %q", val.strVal)
	}
	return val.boolVal, nil
}

func lexCondition(input string) ([]exprToken, error) {
	var tokens []exprToken
	i := 0
	n := len(input)

	for i < n {
		ch := input[i]
		if ch == ' ' || ch == '\t' || ch == '\n' || ch == '\r' {
			i++
			continue
		}

		switch ch {
		case '(':
			tokens = append(tokens, exprToken{kind: tokLParen, text: "(", pos: i})
			i++
		case ')':
			tokens = append(tokens, exprToken{kind: tokRParen, text: ")", pos: i})
			i++
		case '=':
			if i+1 < n && input[i+1] == '=' {
				tokens = append(tokens, exprToken{kind: tokEq, text: "==", pos: i})
				i += 2
			} else {
				return nil, fmt.Errorf("unsupported operator '=' at position %d (use '==')", i)
			}
		case '!':
			if i+1 < n && input[i+1] == '=' {
				tokens = append(tokens, exprToken{kind: tokNeq, text: "!=", pos: i})
				i += 2
			} else {
				tokens = append(tokens, exprToken{kind: tokNot, text: "!", pos: i})
				i++
			}
		case '&':
			if i+1 < n && input[i+1] == '&' {
				tokens = append(tokens, exprToken{kind: tokAnd, text: "&&", pos: i})
				i += 2
			} else {
				return nil, fmt.Errorf("unsupported operator '&' at position %d (use '&&')", i)
			}
		case '|':
			if i+1 < n && input[i+1] == '|' {
				tokens = append(tokens, exprToken{kind: tokOr, text: "||", pos: i})
				i += 2
			} else {
				return nil, fmt.Errorf("unsupported operator '|' at position %d (use '||')", i)
			}
		case '"', '\'':
			quote := ch
			start := i
			i++
			var sb strings.Builder
			closed := false
			for i < n {
				c := input[i]
				if c == '\\' {
					if i+1 >= n {
						return nil, fmt.Errorf("unterminated escape sequence in string literal at position %d", start)
					}
					next := input[i+1]
					switch next {
					case '"', '\'', '\\':
						sb.WriteByte(next)
					case 'n':
						sb.WriteByte('\n')
					case 't':
						sb.WriteByte('\t')
					default:
						sb.WriteByte(next)
					}
					i += 2
					continue
				}
				if c == quote {
					closed = true
					i++
					break
				}
				sb.WriteByte(c)
				i++
			}
			if !closed {
				return nil, fmt.Errorf("unterminated string literal starting at position %d", start)
			}
			tokens = append(tokens, exprToken{kind: tokString, text: sb.String(), pos: start})
		default:
			if isIdentStart(ch) {
				start := i
				i++
				for i < n && isIdentPart(input[i]) {
					i++
				}
				word := input[start:i]
				switch word {
				case "true":
					tokens = append(tokens, exprToken{kind: tokBool, text: word, boolVal: true, pos: start})
				case "false":
					tokens = append(tokens, exprToken{kind: tokBool, text: word, boolVal: false, pos: start})
				default:
					tokens = append(tokens, exprToken{kind: tokIdent, text: word, pos: start})
				}
			} else {
				return nil, fmt.Errorf("unexpected character or unsupported operator %q at position %d", ch, i)
			}
		}
	}

	tokens = append(tokens, exprToken{kind: tokEOF, pos: n})
	return tokens, nil
}

func isIdentStart(ch byte) bool {
	return (ch >= 'a' && ch <= 'z') || (ch >= 'A' && ch <= 'Z') || (ch >= '0' && ch <= '9') || ch == '_'
}

func isIdentPart(ch byte) bool {
	return isIdentStart(ch) || ch == '-' || ch == '.' || ch == '/' || ch == ':'
}

type exprParser struct {
	tokens []exprToken
	pos    int
}

func (p *exprParser) peek() exprToken {
	if p.pos >= len(p.tokens) {
		return exprToken{kind: tokEOF}
	}
	return p.tokens[p.pos]
}

func (p *exprParser) advance() exprToken {
	tok := p.peek()
	if p.pos < len(p.tokens) {
		p.pos++
	}
	return tok
}

func (p *exprParser) parseOr() (exprValue, error) {
	left, err := p.parseAnd()
	if err != nil {
		return exprValue{}, err
	}
	for p.peek().kind == tokOr {
		op := p.advance()
		right, err := p.parseAnd()
		if err != nil {
			return exprValue{}, err
		}
		if left.kind != valBool || right.kind != valBool {
			return exprValue{}, fmt.Errorf("operator %q requires boolean operands at position %d", op.text, op.pos)
		}
		left = exprValue{kind: valBool, boolVal: left.boolVal || right.boolVal}
	}
	return left, nil
}

func (p *exprParser) parseAnd() (exprValue, error) {
	left, err := p.parseEquality()
	if err != nil {
		return exprValue{}, err
	}
	for p.peek().kind == tokAnd {
		op := p.advance()
		right, err := p.parseEquality()
		if err != nil {
			return exprValue{}, err
		}
		if left.kind != valBool || right.kind != valBool {
			return exprValue{}, fmt.Errorf("operator %q requires boolean operands at position %d", op.text, op.pos)
		}
		left = exprValue{kind: valBool, boolVal: left.boolVal && right.boolVal}
	}
	return left, nil
}

func (p *exprParser) parseEquality() (exprValue, error) {
	left, err := p.parseUnary()
	if err != nil {
		return exprValue{}, err
	}
	if p.peek().kind == tokEq || p.peek().kind == tokNeq {
		op := p.advance()
		right, err := p.parseUnary()
		if err != nil {
			return exprValue{}, err
		}
		var eq bool
		if left.kind == valBool && right.kind == valBool {
			eq = left.boolVal == right.boolVal
		} else {
			eq = left.asString() == right.asString()
		}
		if op.kind == tokNeq {
			eq = !eq
		}
		return exprValue{kind: valBool, boolVal: eq}, nil
	}
	return left, nil
}

func (p *exprParser) parseUnary() (exprValue, error) {
	if p.peek().kind == tokNot {
		op := p.advance()
		val, err := p.parseUnary()
		if err != nil {
			return exprValue{}, err
		}
		if val.kind != valBool {
			return exprValue{}, fmt.Errorf("operator '!' requires a boolean operand at position %d", op.pos)
		}
		return exprValue{kind: valBool, boolVal: !val.boolVal}, nil
	}
	return p.parsePrimary()
}

func (p *exprParser) parsePrimary() (exprValue, error) {
	tok := p.peek()
	switch tok.kind {
	case tokBool:
		p.advance()
		return exprValue{kind: valBool, boolVal: tok.boolVal}, nil
	case tokString, tokIdent:
		p.advance()
		return exprValue{kind: valString, strVal: tok.text}, nil
	case tokLParen:
		p.advance()
		val, err := p.parseOr()
		if err != nil {
			return exprValue{}, err
		}
		if p.peek().kind != tokRParen {
			return exprValue{}, fmt.Errorf("expected closing ')' at position %d", p.peek().pos)
		}
		p.advance()
		return val, nil
	case tokEOF:
		return exprValue{}, fmt.Errorf("unexpected end of condition expression at position %d", tok.pos)
	default:
		return exprValue{}, fmt.Errorf("unexpected token %q at position %d", tok.text, tok.pos)
	}
}
