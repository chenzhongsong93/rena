"""Bounded arithmetic grammar. No Python expression execution is used."""

from __future__ import annotations

import math
import re
from dataclasses import dataclass

from .errors import ProfileError

MAX_CHARACTERS = 4096
MAX_NODES = 1024
MAX_DEPTH = 64
_TOKEN = re.compile(
    r"(?:[0-9]+(?:\.[0-9]*)?|\.[0-9]+)(?:[eE][+-]?[0-9]+)?|[a-z][a-z0-9_]*|[()+*/-]"
)


@dataclass(frozen=True)
class Expression:
    operator: str
    value: str | float | None = None
    arguments: tuple[Expression, ...] = ()
    constant: float | None = None
    depth: int = 1


class _Parser:
    def __init__(self, source: str) -> None:
        self.tokens: list[str] = []
        self.position = 0
        self.nodes = 0
        offset = 0
        while offset < len(source):
            if source[offset].isspace():
                offset += 1
                continue
            token = _TOKEN.match(source, offset)
            if token is None:
                raise ProfileError("expression_syntax", "Unsupported expression token")
            self.tokens.append(token.group())
            offset = token.end()

    def peek(self) -> str:
        return self.tokens[self.position] if self.position < len(self.tokens) else ""

    def node(
        self,
        operator: str,
        value: str | float | None = None,
        arguments: tuple[Expression, ...] = (),
    ) -> Expression:
        self.nodes += 1
        depth = 1 + max((a.depth for a in arguments), default=0)
        if self.nodes > MAX_NODES or depth > MAX_DEPTH:
            raise ProfileError(
                "expression_limit", "Expression node/depth quota exceeded"
            )
        constant = _constant(operator, value, arguments)
        return Expression(operator, value, arguments, constant, depth)

    def parse(self, minimum: int = 0, depth: int = 0) -> Expression:
        if depth >= MAX_DEPTH:
            raise ProfileError("expression_limit", "Expression nesting quota exceeded")
        token = self.peek()
        if not token:
            raise ProfileError("expression_syntax", "Expected an operand")
        self.position += 1
        if token in ("+", "-"):
            left = self.node("u" + token, arguments=(self.parse(30, depth + 1),))
        elif token == "(":
            left = self.parse(0, depth + 1)
            if self.peek() != ")":
                raise ProfileError("expression_syntax", "Expected closing parenthesis")
            self.position += 1
        elif token[0].isdigit() or token[0] == ".":
            number = float(token)
            if not math.isfinite(number):
                raise ProfileError("nonfinite", "Expression constants must be finite")
            left = self.node("number", number)
        elif token[0].islower():
            left = self.node("symbol", token)
        else:
            raise ProfileError("expression_syntax", "Expected a number or identifier")
        while self.peek() in ("+", "-", "*", "/"):
            operator = self.peek()
            precedence = 10 if operator in ("+", "-") else 20
            if precedence < minimum:
                break
            self.position += 1
            right = self.parse(precedence + 1, depth + 1)
            left = self.node(operator, arguments=(left, right))
        return left


def _constant(
    operator: str, value: str | float | None, arguments: tuple[Expression, ...]
) -> float | None:
    if operator == "number":
        assert isinstance(value, float)
        return value
    if operator == "symbol":
        return None
    values = [a.constant for a in arguments]
    if operator == "/" and values[1] == 0:
        raise ProfileError("zero_division", "Constant denominator is zero")
    if any(v is None for v in values):
        return None
    first = values[0]
    assert first is not None
    if operator in ("u+", "u-"):
        return first if operator == "u+" else -first
    second = values[1]
    assert second is not None
    if operator == "+":
        result = first + second
    elif operator == "-":
        result = first - second
    elif operator == "*":
        result = first * second
    else:
        result = first / second
    if not math.isfinite(result):
        raise ProfileError("nonfinite", "Constant arithmetic must remain finite")
    return result


def parse_expression(source: str) -> Expression:
    if not isinstance(source, str) or len(source) > MAX_CHARACTERS:
        raise ProfileError("expression_limit", "Expression exceeds character quota")
    parser = _Parser(source)
    expression = parser.parse()
    if parser.peek():
        raise ProfileError("expression_syntax", "Unexpected trailing token")
    return expression


def expression_symbols(expression: Expression) -> frozenset[str]:
    symbols: set[str] = set()
    pending = [expression]
    while pending:
        node = pending.pop()
        if node.operator == "symbol":
            assert isinstance(node.value, str)
            symbols.add(node.value)
        pending.extend(node.arguments)
    return frozenset(symbols)


def format_expression(expression: Expression) -> str:
    if expression.operator in ("number", "symbol"):
        return str(expression.value)
    args = [format_expression(a) for a in expression.arguments]
    if expression.operator in ("u+", "u-"):
        return f"({expression.operator[1]}{args[0]})"
    return f"({args[0]} {expression.operator} {args[1]})"
