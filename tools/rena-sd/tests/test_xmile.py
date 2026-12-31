"""CF-SD-010: standard initial stock equation and safe deterministic XML."""

import unittest
import xml.etree.ElementTree as ET

from compiler_fixtures import MODEL, RDF, SD, XSD, fixture, term
from rena_sd.model import RunSettings, load_model
from rena_sd.xmile import to_xmile


class XmileTests(unittest.TestCase):
    def test_two_pool_transfer_structure(self):
        document = fixture()
        rows = document["results"]["bindings"]
        for subject, predicate, obj in [
            (MODEL, SD + "element", term("urn:test:other", "uri")),
            ("urn:test:other", RDF, term(SD + "Stock", "uri")),
            ("urn:test:other", SD + "identifier", term("other")),
            ("urn:test:other", SD + "unit", term("mana_unit")),
            ("urn:test:other", SD + "initialValue", term("0", datatype=XSD + "double")),
            ("urn:test:loss", SD + "inflowTo", term("urn:test:other", "uri")),
        ]:
            rows.append(
                {"s": term(subject, "uri"), "p": term(predicate, "uri"), "o": obj}
            )
        root = ET.fromstring(
            to_xmile(load_model(document, MODEL), RunSettings(0, 1, 0.1, 1))
        )
        ns = {"x": "http://docs.oasis-open.org/xmile/ns/XMILE/v1.0"}
        self.assertEqual(
            root.find(".//x:stock[@name='pool']/x:outflow", ns).text, "loss"
        )
        self.assertEqual(
            root.find(".//x:stock[@name='other']/x:inflow", ns).text, "loss"
        )
        self.assertEqual(len(root.findall(".//x:flow", ns)), 1)

    def test_stock_equation_and_flow_and_parameter(self):
        model = load_model(fixture(), MODEL)
        data = to_xmile(model, RunSettings(0, 10, 0.1, 1))
        root = ET.fromstring(data)
        ns = {"x": "http://docs.oasis-open.org/xmile/ns/XMILE/v1.0"}
        self.assertEqual(root.find(".//x:stock/x:eqn", ns).text, "10.0")
        self.assertEqual(root.find(".//x:stock/x:outflow", ns).text, "loss")
        self.assertEqual(root.find(".//x:aux[@name='rate']/x:eqn", ns).text, "0.1")
        self.assertIn(b"&amp;safe", data)
        self.assertEqual(to_xmile(model, RunSettings(0, 10, 0.1, 1)), data)
