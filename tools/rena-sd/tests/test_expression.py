"""CF-SD-007/008: whitelist grammar and bounded expression parsing."""

import unittest

from rena_sd.errors import ProfileError
from rena_sd.expression import expression_symbols, format_expression, parse_expression


class ExpressionTests(unittest.TestCase):
    def test_precedence_and_symbols(self):
        expression = parse_expression("-(pool + 2.5e-1) / rate")
        self.assertEqual(expression_symbols(expression), frozenset({"pool", "rate"}))
        self.assertEqual(format_expression(expression), "((-(pool + 0.25)) / rate)")

    def test_reject_language_escape_and_invalid_numbers(self):
        for source in [
            "__import__('os').system('echo invalid')",
            "x[0]",
            "a.b",
            "sin(a)",
            "1**2",
            "1//2",
            "NaN",
            "1e999",
            "a < 2",
            "",
            "1 2",
        ]:
            with self.subTest(source=source), self.assertRaises(ProfileError):
                parse_expression(source)

    def test_constant_zero_division(self):
        for source in ["1/0", "pool / (2-2)", "1 / -(0)"]:
            with self.subTest(source=source), self.assertRaises(ProfileError):
                parse_expression(source)

    def test_complexity_limits(self):
        balanced = "1"
        for _ in range(9):
            balanced = "(" + balanced + "+" + balanced + ")"
        for source in [
            "(" * 65 + "1" + ")" * 65,
            "-" * 65 + "1",
            "1+" * 600 + "1",
            " " * 4097,
            balanced + "+1",
        ]:
            with self.subTest(size=len(source)), self.assertRaises(ProfileError):
                parse_expression(source)

    def test_constant_overflow_and_dynamic_division(self):
        with self.assertRaises(ProfileError):
            parse_expression("1e308*2")
        self.assertEqual(
            expression_symbols(parse_expression("pool / rate")),
            frozenset({"pool", "rate"}),
        )
