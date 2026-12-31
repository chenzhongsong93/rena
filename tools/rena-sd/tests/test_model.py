"""CF-SD-007~009: typed closed graph, units, causality and quotas."""

import copy
import unittest

from compiler_fixtures import MODEL, RDF, SD, XSD, fixture, replace, term
from rena_sd.errors import ProfileError
from rena_sd.model import (
    RunSettings,
    canonical_model_json,
    format_unit,
    load_model,
    parse_unit,
    validate_settings,
)


class ModelTests(unittest.TestCase):
    def test_engine_normalized_identifier_collision(self):
        # CF-SD-008/010: PySD 3.14.3 collapses runs of underscores.
        document = fixture()
        replace(document, "urn:test:pool", "identifier", "pool__x")
        replace(document, "urn:test:rate", "identifier", "pool_x")
        replace(document, "urn:test:loss", "equation", "pool_x * pool__x")
        with self.assertRaises(ProfileError) as caught:
            load_model(document, MODEL)
        self.assertEqual(caught.exception.code, "identifier")

    def test_engine_reserved_identifiers(self):
        # CF-SD-008/010: builtins and PySD backend names cannot be renamed silently.
        for identifier in (
            "len",
            "allocate_available",
            "load_model_data",
            "datetime",
            "p",
            "initial__time",
        ):
            document = fixture()
            replace(document, "urn:test:rate", "identifier", identifier)
            replace(document, "urn:test:loss", "equation", identifier + " * pool")
            with self.subTest(identifier=identifier):
                with self.assertRaises(ProfileError) as caught:
                    load_model(document, MODEL)
                self.assertEqual(caught.exception.code, "identifier")

    @staticmethod
    def add(document, subject, field, value, kind="literal", datatype=None):
        document["results"]["bindings"].append(
            {
                "s": term(subject, "uri"),
                "p": term(SD + field, "uri"),
                "o": term(value, kind, datatype),
            }
        )

    def test_valid_feedback_and_deterministic_order(self):
        doc = fixture()
        model = load_model(doc, MODEL)
        self.assertEqual(
            [v.identifier for v in model.variables], ["loss", "pool", "rate"]
        )
        reverse = copy.deepcopy(doc)
        reverse["results"]["bindings"].reverse()
        self.assertEqual(
            canonical_model_json(model),
            canonical_model_json(load_model(reverse, MODEL)),
        )

    def test_typed_finite_numbers(self):
        for value, datatype in [
            ("nan", XSD + "double"),
            ("1e999", XSD + "double"),
            ("1", XSD + "integer"),
            ("1", None),
            ("1_0", XSD + "double"),
            ("1", "urn:unknown"),
        ]:
            doc = fixture()
            replace(doc, "urn:test:rate", "value", value, datatype=datatype)
            with (
                self.subTest(value=value, datatype=datatype),
                self.assertRaises(ProfileError),
            ):
                load_model(doc, MODEL)

    def test_required_fields_and_unknown_fields(self):
        for index in range(len(fixture()["results"]["bindings"])):
            doc = fixture()
            # Each triple is mandatory in this minimal model, except a single missing
            # dependency is independently rejected by exact symbol reconciliation.
            del doc["results"]["bindings"][index]
            with self.subTest(index=index), self.assertRaises(ProfileError):
                load_model(doc, MODEL)
        doc = fixture()
        doc["results"]["bindings"].append(
            {"s": term(MODEL, "uri"), "p": term(SD + "unknown", "uri"), "o": term("x")}
        )
        with self.assertRaises(ProfileError):
            load_model(doc, MODEL)

    def test_units_symbols_and_references(self):
        for subject, field, value, kind in [
            ("urn:test:rate", "unit", "hour", "literal"),
            ("urn:test:rate", "unit", "hour^9", "literal"),
            ("urn:test:rate", "identifier", "time", "literal"),
            ("urn:test:rate", "identifier", "pool", "literal"),
            ("urn:test:rate", "identifier", "Rate", "literal"),
            ("urn:test:loss", "equation", "unknown * pool", "literal"),
            ("urn:test:loss", "outflowFrom", "urn:outside", "uri"),
        ]:
            doc = fixture()
            replace(doc, subject, field, value, kind)
            with (
                self.subTest(field=field, value=value),
                self.assertRaises(ProfileError),
            ):
                load_model(doc, MODEL)

    def test_instantaneous_self_cycle(self):
        doc = fixture()
        replace(doc, "urn:test:loss", "equation", "loss")
        rows = doc["results"]["bindings"]
        rows[:] = [r for r in rows if r["p"]["value"] != SD + "dependsOn"]
        rows.append(
            {
                "s": term("urn:test:loss", "uri"),
                "p": term(SD + "dependsOn", "uri"),
                "o": term("urn:test:loss", "uri"),
            }
        )
        with self.assertRaises(ProfileError):
            load_model(doc, MODEL)

    def test_flow_auxiliary_and_flow_flow_cycles(self):
        for kind, loss_kind in (
            ("Flow", "Flow"),
            ("Auxiliary", "Flow"),
            ("Auxiliary", "Auxiliary"),
        ):
            doc = fixture()
            rows = doc["results"]["bindings"]
            rows[:] = [
                r
                for r in rows
                if r["s"]["value"] != "urn:test:rate"
                and not (
                    r["s"]["value"] == "urn:test:loss"
                    and r["p"]["value"] == SD + "dependsOn"
                )
            ]
            replace(doc, "urn:test:loss", "equation", "rate")
            for predicate, obj in [
                (RDF, term(SD + kind, "uri")),
                (SD + "identifier", term("rate")),
                (SD + "unit", term("mana_unit/hour")),
                (SD + "equation", term("loss")),
                (SD + "dependsOn", term("urn:test:loss", "uri")),
            ]:
                rows.append(
                    {
                        "s": term("urn:test:rate", "uri"),
                        "p": term(predicate, "uri"),
                        "o": obj,
                    }
                )
            rows.append(
                {
                    "s": term("urn:test:loss", "uri"),
                    "p": term(SD + "dependsOn", "uri"),
                    "o": term("urn:test:rate", "uri"),
                }
            )
            if kind == "Flow":
                rows.append(
                    {
                        "s": term("urn:test:rate", "uri"),
                        "p": term(SD + "inflowTo", "uri"),
                        "o": term("urn:test:pool", "uri"),
                    }
                )
            if loss_kind == "Auxiliary":
                rows[:] = [
                    row for row in rows if row["p"]["value"] != SD + "outflowFrom"
                ]
                for row in rows:
                    if (
                        row["s"]["value"] == "urn:test:loss"
                        and row["p"]["value"] == RDF
                    ):
                        row["o"] = term(SD + loss_kind, "uri")
            with (
                self.subTest(kind=kind, loss_kind=loss_kind),
                self.assertRaises(ProfileError) as caught,
            ):
                load_model(doc, MODEL)
            self.assertEqual(caught.exception.code, "instantaneous_cycle")

    def test_settings(self):
        validate_settings(RunSettings(0, 10, 0.1, 1), 3)
        validate_settings(RunSettings(0.2, 0.3, 0.1, 0.1), 3)
        for settings in [
            RunSettings(0, 0, 1, 1),
            RunSettings(0, 1, 0, 1),
            RunSettings(0, 1, 0.3, 1),
            RunSettings(0, 1, 0.1, 0.15),
            RunSettings(0, float("inf"), 1, 1),
            RunSettings(0, 1, 1, 1, "rk4"),
            RunSettings(0, 1e7, 1, 1),
            RunSettings(0, 1, 1e-5, 1e-5),
        ]:
            with self.subTest(settings=settings), self.assertRaises(ProfileError):
                validate_settings(settings, 1000)

    def test_closed_graph_and_binding_types(self):
        cases = []
        wrong_model = fixture()
        cases.append((wrong_model, "urn:wrong:model"))
        orphan = fixture()
        self.add(orphan, "urn:orphan", "identifier", "orphan")
        cases.append((orphan, MODEL))
        literal_subject = fixture()
        literal_subject["results"]["bindings"][0]["s"]["type"] = "literal"
        cases.append((literal_subject, MODEL))
        multiple_types = fixture()
        multiple_types["results"]["bindings"].append(
            {
                "s": term("urn:test:pool", "uri"),
                "p": term(RDF, "uri"),
                "o": term(SD + "Parameter", "uri"),
            }
        )
        cases.append((multiple_types, MODEL))
        duplicate_value = fixture()
        self.add(
            duplicate_value,
            "urn:test:pool",
            "initialValue",
            "11",
            datatype=XSD + "double",
        )
        cases.append((duplicate_value, MODEL))
        for document, expected in cases:
            with (
                self.subTest(expected=expected, document=document),
                self.assertRaises(ProfileError),
            ):
                load_model(document, expected)

    def test_stock_bounds_and_inapplicable_fields(self):
        for subject, field, value in [
            ("urn:test:pool", "minValue", "11"),
            ("urn:test:pool", "maxValue", "9"),
            ("urn:test:rate", "initialValue", "1"),
            ("urn:test:loss", "value", "1"),
        ]:
            document = fixture()
            self.add(document, subject, field, value, datatype=XSD + "double")
            with (
                self.subTest(subject=subject, field=field),
                self.assertRaises(ProfileError),
            ):
                load_model(document, MODEL)

    def test_all_variable_bounds(self):
        document = fixture()
        self.add(document, "urn:test:rate", "minValue", "0", datatype=XSD + "double")
        self.add(document, "urn:test:loss", "maxValue", "2", datatype=XSD + "double")
        model = load_model(document, MODEL)
        self.assertEqual(model.variables[0].maximum, 2)
        self.assertEqual(model.variables[2].minimum, 0)
        for iri, low, high in [
            ("urn:test:rate", "0.2", "1"),
            ("urn:test:rate", "0", "0.01"),
            ("urn:test:loss", "2", "1"),
        ]:
            document = fixture()
            self.add(document, iri, "minValue", low, datatype=XSD + "double")
            self.add(document, iri, "maxValue", high, datatype=XSD + "double")
            with self.subTest(iri=iri, low=low), self.assertRaises(ProfileError):
                load_model(document, MODEL)

    def test_open_source_and_port_rejections(self):
        document = fixture()
        for row in document["results"]["bindings"]:
            if row["p"]["value"] == SD + "outflowFrom":
                row["p"]["value"] = SD + "inflowTo"
        model = load_model(document, MODEL)
        self.assertEqual(model.variables[0].target, "urn:test:pool")
        self.assertIsNone(model.variables[0].source)
        for port in ("urn:test:pool", "urn:test:rate"):
            document = fixture()
            self.add(document, "urn:test:loss", "inflowTo", port, "uri")
            with self.subTest(port=port), self.assertRaises(ProfileError):
                load_model(document, MODEL)

    def test_units_algebra(self):
        for text in (
            "1",
            "hour",
            "mana_unit/hour",
            "hour^-1*mana_unit",
            "1/hour/mana_unit",
        ):
            self.assertEqual(
                parse_unit(format_unit(parse_unit(text))), parse_unit(text)
            )
        for text in (
            "second",
            "hour+hour",
            "hour^9",
            "hour/hour^9",
            "hour**2",
            "",
            "hour^8*hour",
        ):
            with self.subTest(text=text), self.assertRaises(ProfileError):
                parse_unit(text)
        document = fixture()
        replace(document, "urn:test:loss", "equation", "rate + pool")
        with self.assertRaises(ProfileError):
            load_model(document, MODEL)

    def test_model_response_quota(self):
        document = fixture()
        document["padding"] = "x" * (8 * 1024 * 1024)
        with self.assertRaises(ProfileError):
            load_model(document, MODEL)
        document = fixture()
        for index in range(1001):
            self.add(document, MODEL, "element", "urn:extra:" + str(index), "uri")
        with self.assertRaises(ProfileError):
            load_model(document, MODEL)

    def test_metadata_and_typed_strings(self):
        document = fixture()
        replace(
            document, "urn:test:pool", "identifier", "pool", datatype=XSD + "string"
        )
        document["results"]["bindings"].append(
            {
                "s": term(MODEL, "uri"),
                "p": term("http://www.w3.org/2000/01/rdf-schema#label", "uri"),
                "o": dict(term("模型 < & >"), **{"xml:lang": "zh"}),
            }
        )
        load_model(document, MODEL)
        for field, value in [
            ("profileVersion", "scalar-2"),
            ("expressionLanguage", "python"),
            ("timeUnit", "hour/hour*hour"),
        ]:
            document = fixture()
            replace(document, MODEL, field, value)
            with self.subTest(field=field), self.assertRaises(ProfileError):
                load_model(document, MODEL)

    def test_time_grid_must_advance(self):
        for settings in (
            RunSettings(0, 1e-10, 1, 1),
            RunSettings(1e16, 1e16 + 2, 0.1, 1),
        ):
            with self.subTest(settings=settings), self.assertRaises(ProfileError):
                validate_settings(settings)

    def test_structured_failure_location(self):
        document = fixture()
        replace(document, "urn:test:rate", "value", "1", datatype="urn:unsupported")
        with self.assertRaises(ProfileError) as caught:
            load_model(document, MODEL)
        self.assertEqual(caught.exception.to_dict()["resource"], "urn:test:rate")
        self.assertEqual(caught.exception.field, "value")
