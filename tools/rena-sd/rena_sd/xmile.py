"""Deterministic XMILE 1.0 export for the supported scalar subset."""

import xml.etree.ElementTree as ET
from typing import cast

from .expression import format_expression
from .model import Model, RunSettings, Variable, format_unit, validate_settings

NAMESPACE = "http://docs.oasis-open.org/xmile/ns/XMILE/v1.0"


def _child(
    parent: ET.Element,
    name: str,
    text: str | None = None,
    attributes: dict[str, str] | None = None,
) -> ET.Element:
    element = ET.SubElement(parent, name, attributes or {})
    element.text = text
    return element


def _variable(
    parent: ET.Element, variable: Variable, variables: tuple[Variable, ...]
) -> None:
    tag = (
        "stock"
        if variable.kind == "Stock"
        else "flow"
        if variable.kind == "Flow"
        else "aux"
    )
    element = _child(parent, tag, attributes={"name": variable.identifier})
    if variable.kind == "Stock":
        _child(element, "eqn", str(variable.initial_value))
        for flow in variables:
            if flow.target == variable.iri:
                _child(element, "inflow", flow.identifier)
            if flow.source == variable.iri:
                _child(element, "outflow", flow.identifier)
    elif variable.kind == "Parameter":
        _child(element, "eqn", str(variable.value))
    else:
        assert variable.expression is not None
        _child(element, "eqn", format_expression(variable.expression))
    _child(element, "units", format_unit(variable.unit))


def to_xmile(model: Model, settings: RunSettings) -> bytes:
    validate_settings(settings, len(model.variables))
    root = ET.Element("xmile", {"xmlns": NAMESPACE, "version": "1.0"})
    header = _child(root, "header")
    _child(header, "name", model.iri)
    _child(header, "vendor", "rena")
    _child(header, "product", "rena-sd", {"version": "0.4.0-beta"})
    specs = _child(
        root,
        "sim_specs",
        attributes={"method": "Euler", "time_units": format_unit(model.time_unit)},
    )
    _child(specs, "start", str(settings.start))
    _child(specs, "stop", str(settings.stop))
    _child(specs, "dt", str(settings.dt))
    variables = _child(_child(root, "model"), "variables")
    ordered = tuple(sorted(model.variables, key=lambda variable: variable.identifier))
    for variable in ordered:
        _variable(variables, variable, ordered)
    ET.indent(root, space="  ")
    return cast(bytes, ET.tostring(root, encoding="utf-8", xml_declaration=True))
