"""Closed scalar model fixture shared by compiler tests (CF-SD-007~010)."""

SD = "https://rena.dev/ns/sd#"
RDF = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type"
XSD = "http://www.w3.org/2001/XMLSchema#"
MODEL = "urn:test:model&safe"


def term(value, kind="literal", datatype=None):
    result = {"type": kind, "value": value}
    if datatype:
        result["datatype"] = datatype
    return result


def fixture():
    rows = []

    def add(subject, predicate, value, kind="literal", datatype=None):
        rows.append(
            {
                "s": term(subject, "uri"),
                "p": term(predicate, "uri"),
                "o": term(value, kind, datatype),
            }
        )

    add(MODEL, RDF, SD + "Model", "uri")
    for key, value in [
        ("profileVersion", "scalar-1"),
        ("expressionLanguage", "rena-sd-expr-1"),
        ("timeUnit", "hour"),
    ]:
        add(MODEL, SD + key, value)
    for name, kind, unit in [
        ("pool", "Stock", "mana_unit"),
        ("rate", "Parameter", "1/hour"),
        ("loss", "Flow", "mana_unit/hour"),
    ]:
        iri = "urn:test:" + name
        add(MODEL, SD + "element", iri, "uri")
        add(iri, RDF, SD + kind, "uri")
        add(iri, SD + "identifier", name)
        add(iri, SD + "unit", unit)
    add("urn:test:pool", SD + "initialValue", "10.0", datatype=XSD + "double")
    add("urn:test:rate", SD + "value", "0.1", datatype=XSD + "double")
    add("urn:test:loss", SD + "equation", "rate * pool")
    add("urn:test:loss", SD + "outflowFrom", "urn:test:pool", "uri")
    for name in ("pool", "rate"):
        add("urn:test:loss", SD + "dependsOn", "urn:test:" + name, "uri")
    return {"head": {"vars": ["s", "p", "o"]}, "results": {"bindings": rows}}


def replace(document, subject, field, value, kind="literal", datatype=None):
    for row in document["results"]["bindings"]:
        if row["s"]["value"] == subject and row["p"]["value"] == SD + field:
            row["o"] = term(value, kind, datatype)
            return
    raise AssertionError("fixture field missing")
