"""Closed scalar-1 RDF model compiler and deterministic immutable IR."""

from __future__ import annotations

import json
import keyword
import math
import re
from collections import deque
from collections.abc import Mapping
from dataclasses import asdict, dataclass
from typing import Literal, cast

from .errors import ProfileError
from .expression import (
    Expression,
    expression_symbols,
    format_expression,
    parse_expression,
)

SD = "https://rena.dev/ns/sd#"
RDF_TYPE = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type"
XSD = "http://www.w3.org/2001/XMLSchema#"
RDFS = "http://www.w3.org/2000/01/rdf-schema#"
MAX_MODEL_BYTES = 8 * 1024 * 1024
MAX_VARIABLES = 1000
MAX_STEPS = 1_000_000
MAX_SAMPLES = 100_000
MAX_OUTPUTS = 1_000_000
MAX_UNIT_POWER = 8
_IDENTIFIER = re.compile(r"[a-z][a-z0-9_]*\Z", re.ASCII)
_NUMBER = re.compile(
    r"[+-]?(?:[0-9]+(?:\.[0-9]*)?|\.[0-9]+)(?:[eE][+-]?[0-9]+)?\Z", re.ASCII
)
# PySD 3.14.3 builders/python/namespace.py NamespaceManager._reserved_words,
# filtered to scalar-1's lowercase ASCII identifiers. Captured from the pinned
# Python 3.13.11 validation environment; compiler imports remain stdlib-only.
# Source SHA256: c9b75263f53f198930f35213772bf4b6b431ef608361097a7bf766de99279e09.
# Includes backend module exports/imports and Python builtins, not only keywords.
_PYSD_RESERVED = frozenset(
    [
        "abs",
        "active_initial",
        "aiter",
        "all",
        "allocate_available",
        "allocate_by_priority",
        "and",
        "anext",
        "any",
        "as",
        "ascii",
        "assert",
        "async",
        "await",
        "bin",
        "bool",
        "break",
        "breakpoint",
        "bytearray",
        "bytes",
        "callable",
        "chr",
        "class",
        "classmethod",
        "compile",
        "complex",
        "compute_shape",
        "constant_cache",
        "continue",
        "copyright",
        "credits",
        "dataclass",
        "datetime",
        "deepcopy",
        "def",
        "del",
        "delattr",
        "detect_encoding",
        "dict",
        "dir",
        "divmod",
        "elif",
        "else",
        "enumerate",
        "erfc",
        "eval",
        "except",
        "exec",
        "exit",
        "filter",
        "finally",
        "float",
        "for",
        "format",
        "from",
        "frozenset",
        "get_current_computer_time",
        "get_key_and_value_by_insensitive_key_or_value",
        "get_return_elements",
        "get_time_value",
        "getattr",
        "global",
        "globals",
        "hasattr",
        "hash",
        "help",
        "hex",
        "id",
        "if",
        "if_then_else",
        "import",
        "importlib",
        "in",
        "incomplete",
        "input",
        "inspect",
        "int",
        "integer",
        "invert_matrix",
        "is",
        "isinstance",
        "issubclass",
        "iter",
        "itertools",
        "json",
        "lambda",
        "least_squares",
        "len",
        "license",
        "list",
        "load_model_data",
        "load_modules",
        "load_outputs",
        "load_workbook",
        "locals",
        "map",
        "max",
        "memoryview",
        "min",
        "modulo",
        "next",
        "nonlocal",
        "not",
        "not_implemented_function",
        "np",
        "object",
        "oct",
        "open",
        "or",
        "ord",
        "os",
        "p",
        "pass",
        "pd",
        "pow",
        "print",
        "print_objects_format",
        "prod",
        "progressbar",
        "property",
        "pulse",
        "quantum",
        "quit",
        "raise",
        "ramp",
        "random",
        "range",
        "re",
        "rearrange",
        "repr",
        "return",
        "reversed",
        "round",
        "set",
        "setattr",
        "slice",
        "sorted",
        "staticmethod",
        "step",
        "str",
        "sum",
        "super",
        "try",
        "tuple",
        "type",
        "utils",
        "vars",
        "vector_rank",
        "vector_reorder",
        "vector_select",
        "vector_sort_order",
        "vmax",
        "vmin",
        "warn",
        "warnings",
        "while",
        "with",
        "wraps",
        "xidz",
        "xr",
        "xrsplit",
        "yield",
        "zidz",
        "zip",
    ]
)
_RESERVED = (
    _PYSD_RESERVED
    | frozenset(keyword.kwlist)
    | frozenset(
        {
            "time",
            "initial_time",
            "final_time",
            "time_step",
            "saveper",
            "dt",
            "start",
            "stop",
            "integ",
            "initial",
            "abs",
            "min",
            "max",
            "exp",
            "ln",
            "log",
            "sqrt",
            "sin",
            "cos",
            "tan",
            "pi",
            "inf",
            "nan",
            "true",
            "false",
            "if_then_else",
            "step",
            "pulse",
            "ramp",
            "delay",
            "smooth",
            "random",
            "lookup",
            "active_initial",
            "modulo",
            "integer",
            "zidz",
            "xidz",
            "model",
            "np",
            "xr",
            "math",
            "pysd",
            "outer_references",
            "component",
            "components",
            "subs",
            "cache",
            "return",
            "sum",
            "prod",
            "vector",
        }
    )
)
Kind = Literal["Stock", "Flow", "Auxiliary", "Parameter"]


@dataclass(frozen=True)
class Unit:
    powers: tuple[tuple[str, int], ...]


@dataclass(frozen=True)
class Variable:
    iri: str
    identifier: str
    kind: Kind
    unit: Unit
    expression: Expression | None = None
    value: float | None = None
    initial_value: float | None = None
    minimum: float | None = None
    maximum: float | None = None
    source: str | None = None
    target: str | None = None


@dataclass(frozen=True)
class Model:
    iri: str
    profile_version: str
    expression_language: str
    time_unit: Unit
    variables: tuple[Variable, ...]


@dataclass(frozen=True)
class RunSettings:
    start: float
    stop: float
    dt: float
    saveper: float
    method: str = "euler"


@dataclass(frozen=True)
class _Term:
    kind: str
    value: str
    datatype: str = ""
    language: str = ""


def _error(
    code: str, message: str, resource: str = "", field: str = ""
) -> ProfileError:
    return ProfileError(code, message, resource, field)


def _valid_iri(value: str) -> bool:
    return bool(re.match(r"^[A-Za-z][A-Za-z0-9+.-]*:", value)) and not any(
        ord(c) <= 32 or c in '<>"{}|\\^`' or 0xD800 <= ord(c) <= 0xDFFF for c in value
    )


def _read_term(value: object) -> _Term:
    if not isinstance(value, Mapping):
        raise _error("binding", "RDF term must be an object")
    kind, lexical = value.get("type"), value.get("value")
    datatype, language = value.get("datatype", ""), value.get("xml:lang", "")
    if not all(isinstance(v, str) for v in (kind, lexical, datatype, language)):
        raise _error("binding", "RDF term fields must be strings")
    if kind not in ("uri", "literal") or set(value) - {
        "type",
        "value",
        "datatype",
        "xml:lang",
    }:
        raise _error("binding", "Unsupported RDF term shape")
    assert isinstance(lexical, str)
    if kind == "uri" and (datatype or language or not _valid_iri(lexical)):
        raise _error("binding", "Invalid IRI term")
    if any(
        ord(c) < 32
        and c not in "\t\r\n"
        or 0xD800 <= ord(c) <= 0xDFFF
        or ord(c) in (0xFFFE, 0xFFFF)
        for c in lexical
    ):
        raise _error("binding", "Invalid XML character in RDF lexical form")
    return _Term(cast(str, kind), lexical, cast(str, datatype), cast(str, language))


def _graph(document: Mapping[str, object]) -> dict[str, dict[str, set[_Term]]]:
    try:
        size = len(json.dumps(document, ensure_ascii=True, allow_nan=False).encode())
    except (TypeError, ValueError, RecursionError) as exc:
        raise _error("binding", "Model must be finite bounded JSON") from exc
    if size > MAX_MODEL_BYTES:
        raise _error("model_limit", "Model response exceeds 8 MiB")
    results = document.get("results")
    if not isinstance(results, Mapping) or not isinstance(
        results.get("bindings"), list
    ):
        raise _error("binding", "Expected SELECT results.bindings")
    graph: dict[str, dict[str, set[_Term]]] = {}
    for row in results["bindings"]:
        if not isinstance(row, Mapping) or set(row) != {"s", "p", "o"}:
            raise _error("binding", "Each row must bind exactly s, p and o")
        subject, predicate, obj = (_read_term(row[key]) for key in ("s", "p", "o"))
        if subject.kind != "uri" or predicate.kind != "uri":
            raise _error("binding", "Subjects and predicates must be IRIs")
        graph.setdefault(subject.value, {}).setdefault(predicate.value, set()).add(obj)
    return graph


class _Fields:
    def __init__(self, iri: str, fields: dict[str, set[_Term]]) -> None:
        self.iri = iri
        self.fields = fields

    def one(self, field: str, required: bool = True) -> _Term | None:
        values = self.fields.get(RDF_TYPE if field == "type" else SD + field, set())
        if len(values) > 1 or (required and not values):
            raise _error(
                "cardinality",
                "Expected exactly one value"
                if required
                else "Expected at most one value",
                self.iri,
                field,
            )
        return next(iter(values), None)

    def text(self, field: str) -> str:
        value = self.one(field)
        assert value is not None
        if (
            value.kind != "literal"
            or value.language
            or value.datatype not in ("", XSD + "string")
        ):
            raise _error(
                "datatype", "Expected an untagged string literal", self.iri, field
            )
        return value.value

    def reference(self, field: str, required: bool = True) -> str | None:
        value = self.one(field, required)
        if value is None:
            return None
        if value.kind != "uri":
            raise _error("datatype", "Expected an IRI", self.iri, field)
        return value.value

    def number(self, field: str, required: bool = True) -> float | None:
        value = self.one(field, required)
        if value is None:
            return None
        if (
            value.kind != "literal"
            or value.datatype != XSD + "double"
            or value.language
        ):
            raise _error("datatype", "Expected xsd:double", self.iri, field)
        if not _NUMBER.fullmatch(value.value) or not math.isfinite(float(value.value)):
            raise _error(
                "nonfinite",
                "Expected a finite xsd:double lexical form",
                self.iri,
                field,
            )
        return float(value.value)

    def references(self, field: str) -> set[str]:
        values = self.fields.get(SD + field, set())
        if any(value.kind != "uri" for value in values):
            raise _error("datatype", "Expected IRI references", self.iri, field)
        return {value.value for value in values}

    def allowed(self, names: set[str]) -> None:
        allowed = {RDF_TYPE, RDFS + "label", RDFS + "comment"} | {SD + n for n in names}
        for predicate, objects in self.fields.items():
            if predicate not in allowed:
                raise _error(
                    "unknown_field",
                    "Unsupported field for resource type",
                    self.iri,
                    predicate,
                )
            if predicate in (RDFS + "label", RDFS + "comment") and any(
                o.kind != "literal" for o in objects
            ):
                raise _error(
                    "datatype", "Label/comment must be literals", self.iri, predicate
                )


def _unit(powers: Mapping[str, int]) -> Unit:
    if any(abs(value) > MAX_UNIT_POWER for value in powers.values()):
        raise _error("unit", "Unit power exceeds scalar-1 bounds")
    return Unit(tuple(sorted((key, value) for key, value in powers.items() if value)))


def parse_unit(source: str) -> Unit:
    if len(source) > 256:
        raise _error("unit", "Unit expression too long")
    parts = re.split(r"([*/])", source.replace(" ", ""))
    powers: dict[str, int] = {}
    sign = 1
    for index, part in enumerate(parts):
        if index % 2:
            sign = 1 if part == "*" else -1
            continue
        match = re.fullmatch(r"(1|hour|mana_unit)(?:\^(-?[0-9]+))?", part)
        if not match:
            raise _error("unit", "Unsupported unit expression")
        base = match[1]
        exponent = int(match[2] or "1")
        if abs(exponent) > MAX_UNIT_POWER:
            raise _error("unit", "Unit power exceeds scalar-1 bounds")
        if base != "1":
            powers[base] = powers.get(base, 0) + sign * exponent
            _unit(powers)
    return _unit(powers)


def format_unit(unit: Unit) -> str:
    positive = [
        name if power == 1 else f"{name}^{power}"
        for name, power in unit.powers
        if power > 0
    ]
    negative = [
        name if power == -1 else f"{name}^{-power}"
        for name, power in unit.powers
        if power < 0
    ]
    return "*".join(positive or ["1"]) + "".join("/" + item for item in negative)


def _combine_units(left: Unit, right: Unit, sign: int) -> Unit:
    powers = dict(left.powers)
    for name, power in right.powers:
        powers[name] = powers.get(name, 0) + sign * power
    return _unit(powers)


def infer_unit(expression: Expression, symbols: Mapping[str, Unit]) -> Unit:
    if expression.operator == "number":
        return Unit(())
    if expression.operator == "symbol":
        assert isinstance(expression.value, str)
        if expression.value not in symbols:
            raise _error("reference", "Unknown expression symbol: " + expression.value)
        return symbols[expression.value]
    units = [infer_unit(arg, symbols) for arg in expression.arguments]
    if expression.operator in ("u+", "u-"):
        return units[0]
    if expression.operator in ("+", "-"):
        if units[0] != units[1]:
            raise _error("unit", "Addition/subtraction requires equal units")
        return units[0]
    return _combine_units(units[0], units[1], 1 if expression.operator == "*" else -1)


def _variable(fields: _Fields) -> Variable:
    kind_iri = fields.reference("type")
    kinds = {SD + kind: kind for kind in ("Stock", "Flow", "Auxiliary", "Parameter")}
    if kind_iri not in kinds:
        raise _error("type", "Expected a supported element type", fields.iri, "type")
    kind = cast(Kind, kinds[kind_iri])
    specific = {
        "Stock": {"initialValue", "minValue", "maxValue"},
        "Parameter": {"value"},
        "Flow": {"equation", "dependsOn", "outflowFrom", "inflowTo"},
        "Auxiliary": {"equation", "dependsOn"},
    }
    fields.allowed({"identifier", "unit", "minValue", "maxValue"} | specific[kind])
    identifier = fields.text("identifier")
    if (
        not _IDENTIFIER.fullmatch(identifier)
        or _engine_identifier(identifier) in _RESERVED
    ):
        raise _error(
            "identifier", "Unsafe or reserved identifier", fields.iri, "identifier"
        )
    try:
        unit = parse_unit(fields.text("unit"))
    except ProfileError as exc:
        raise _error(exc.code, exc.message, fields.iri, "unit") from exc
    try:
        expression = (
            parse_expression(fields.text("equation"))
            if kind in ("Flow", "Auxiliary")
            else None
        )
    except ProfileError as exc:
        raise _error(exc.code, exc.message, fields.iri, "equation") from exc
    variable = Variable(
        fields.iri,
        identifier,
        kind,
        unit,
        expression,
        fields.number("value") if kind == "Parameter" else None,
        fields.number("initialValue") if kind == "Stock" else None,
        fields.number("minValue", False),
        fields.number("maxValue", False),
        fields.reference("outflowFrom", False),
        fields.reference("inflowTo", False),
    )
    if kind == "Flow" and (
        not (variable.source or variable.target) or variable.source == variable.target
    ):
        raise _error(
            "port",
            "Flow requires distinct stock endpoints and at least one port",
            fields.iri,
        )
    _validate_bounds(variable)
    return variable


def _validate_bounds(variable: Variable) -> None:
    value = variable.initial_value if variable.kind == "Stock" else variable.value
    low, high = variable.minimum, variable.maximum
    if low is not None and high is not None and low > high:
        raise _error("range", "Variable bounds are reversed", variable.iri)
    if value is not None and (
        low is not None and value < low or high is not None and value > high
    ):
        field = "initialValue" if variable.kind == "Stock" else "value"
        raise _error(
            "range",
            "Variable initial/constant value outside bounds",
            variable.iri,
            field,
        )


def _validate_links(
    variables: tuple[Variable, ...], graph: dict[str, dict[str, set[_Term]]]
) -> None:
    by_iri = {v.iri: v for v in variables}
    by_symbol = {v.identifier: v for v in variables}
    units = {v.identifier: v.unit for v in variables}
    dependencies: dict[str, set[str]] = {}
    for variable in variables:
        for port in (variable.source, variable.target):
            if port is not None:
                if port not in by_iri or by_iri[port].kind != "Stock":
                    raise _error(
                        "port",
                        "Flow endpoint must be a stock in this model",
                        variable.iri,
                    )
                if variable.unit != _combine_units(
                    by_iri[port].unit, parse_unit("hour"), -1
                ):
                    raise _error(
                        "unit", "Flow unit must equal stock unit per hour", variable.iri
                    )
        if variable.expression is None:
            continue
        names = expression_symbols(variable.expression)
        if not names <= by_symbol.keys():
            raise _error(
                "reference",
                "Expression references unknown symbols",
                variable.iri,
                "equation",
            )
        expected = {by_symbol[name].iri for name in names}
        declared = _Fields(variable.iri, graph[variable.iri]).references("dependsOn")
        if expected != declared:
            raise _error(
                "dependency",
                "dependsOn must exactly match expression references",
                variable.iri,
                "dependsOn",
            )
        if infer_unit(variable.expression, units) != variable.unit:
            raise _error(
                "unit",
                "Expression unit differs from declared unit",
                variable.iri,
                "equation",
            )
        dependencies[variable.iri] = {
            iri for iri in expected if by_iri[iri].kind in ("Flow", "Auxiliary")
        }
    _validate_acyclic(dependencies)


def _validate_acyclic(dependencies: dict[str, set[str]]) -> None:
    incoming = {iri: len(deps) for iri, deps in dependencies.items()}
    consumers: dict[str, list[str]] = {}
    for iri, deps in dependencies.items():
        for dependency in deps:
            consumers.setdefault(dependency, []).append(iri)
    ready = deque(iri for iri, count in incoming.items() if count == 0)
    count = 0
    while ready:
        count += 1
        for consumer in consumers.get(ready.popleft(), []):
            incoming[consumer] -= 1
            if incoming[consumer] == 0:
                ready.append(consumer)
    if count != len(dependencies):
        raise _error(
            "instantaneous_cycle", "Flow/Auxiliary instantaneous dependency cycle"
        )


def _engine_identifier(identifier: str) -> str:
    """PySD normalization remaining after our lowercase ASCII lexical gate."""
    return re.sub(r"_+", "_", identifier)


def load_model(document: Mapping[str, object], expected_model_iri: str) -> Model:
    graph = _graph(document)
    models = {
        iri
        for iri, fields in graph.items()
        if _Term("uri", SD + "Model") in fields.get(RDF_TYPE, set())
    }
    if models != {expected_model_iri}:
        raise _error(
            "model", "Expected exactly the requested Model", expected_model_iri
        )
    fields = _Fields(expected_model_iri, graph[expected_model_iri])
    fields.allowed({"profileVersion", "expressionLanguage", "timeUnit", "element"})
    fields.reference("type")
    profile, language = fields.text("profileVersion"), fields.text("expressionLanguage")
    if profile != "scalar-1" or language != "rena-sd-expr-1":
        raise _error(
            "profile", "Unsupported profile or expression language", expected_model_iri
        )
    if fields.text("timeUnit") != "hour":
        raise _error(
            "unit", "scalar-1 time unit must be hour", expected_model_iri, "timeUnit"
        )
    time_unit = parse_unit("hour")
    elements = fields.references("element")
    if not 1 <= len(elements) <= MAX_VARIABLES:
        raise _error(
            "model_limit", "Model must have 1 to 1000 elements", expected_model_iri
        )
    if set(graph) != elements | {expected_model_iri} or expected_model_iri in elements:
        raise _error(
            "closure",
            "Graph resources must exactly match the model element closure",
            expected_model_iri,
        )
    variables = tuple(
        sorted(
            (_variable(_Fields(iri, graph[iri])) for iri in sorted(elements)),
            key=lambda variable: variable.identifier,
        )
    )
    if len({_engine_identifier(v.identifier) for v in variables}) != len(variables):
        raise _error(
            "identifier",
            "Element identifiers must be unique after engine normalization",
            expected_model_iri,
        )
    _validate_links(variables, graph)
    return Model(expected_model_iri, profile, language, time_unit, variables)


def _aligned(ratio: float) -> bool:
    return math.isfinite(ratio) and math.isclose(
        ratio, round(ratio), rel_tol=0, abs_tol=1e-8
    )


def validate_settings(settings: RunSettings, variable_count: int = 1) -> None:
    values = (settings.start, settings.stop, settings.dt, settings.saveper)
    if any(
        isinstance(v, bool) or not isinstance(v, (int, float)) or not math.isfinite(v)
        for v in values
    ):
        raise _error("settings", "All simulation times must be finite numbers")
    if (
        settings.method != "euler"
        or settings.stop <= settings.start
        or settings.dt <= 0
        or settings.saveper <= 0
    ):
        raise _error("settings", "Require euler, stop > start and positive dt/saveper")
    span = settings.stop - settings.start
    if (
        settings.start + settings.dt <= settings.start
        or settings.stop - settings.dt >= settings.stop
    ):
        raise _error("settings", "Integration step cannot advance floating-point time")
    ratios = (
        span / settings.dt,
        settings.saveper / settings.dt,
        span / settings.saveper,
    )
    if not all(_aligned(ratio) and round(ratio) >= 1 for ratio in ratios):
        raise _error(
            "settings", "Stop and sampling grid must align with integration steps"
        )
    if (
        not isinstance(variable_count, int)
        or isinstance(variable_count, bool)
        or not 1 <= variable_count <= MAX_VARIABLES
    ):
        raise _error("settings", "Invalid variable count")
    steps, samples = round(ratios[0]), round(ratios[2]) + 1
    if (
        steps > MAX_STEPS
        or samples > MAX_SAMPLES
        or samples * variable_count > MAX_OUTPUTS
    ):
        raise _error("settings_limit", "Simulation step/sample/output quota exceeded")


def canonical_model_json(model: Model) -> bytes:
    data = asdict(model)
    data["variables"] = [
        dict(
            asdict(variable),
            expression=(
                format_expression(variable.expression)
                if variable.expression is not None
                else None
            ),
        )
        for variable in sorted(model.variables, key=lambda value: value.identifier)
    ]
    return json.dumps(
        data, sort_keys=True, separators=(",", ":"), ensure_ascii=True, allow_nan=False
    ).encode("utf-8")
