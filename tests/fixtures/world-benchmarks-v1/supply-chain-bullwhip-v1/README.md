# Benchmark 5: `supply-chain-bullwhip-v1` (Multi-Echelon Logistics Disruption & Rerouting)

Domain-independent supply-chain benchmark exercising Rena ON-HDS beyond narrative use cases:

1. **Multi-Echelon Flow Topology**: Coupled `LinkShipment` + `RegionalDemand` ODE (`120 + (25 - 30)*t = 80 unit` at `8d` baseline vs `120 - 30*t <= 20` `StockoutCrisis` at `3.3333d` when `SeaLink` is blocked).
2. **Counterfactual Rerouting & Bottleneck Proof**: `BeamHybridPlanner` discovers `OpenAirBridge` (`+24 - 30` net, `72 >= 50` at `8d`); when `air_clearance` is revoked to `0.0`, `search_witnesses` returns `BottleneckCore` citing `air_clearance`.
3. **Asymmetric Epistemic Audit & Tenant Security**: `CausalEpisodeSession` detects stale belief on `Claim_SeaPortClosed`, depleted-inventory hallucination, and invalid stock bounds while enforcing HMAC-SHA256 `TenantSourceAclHook` admission.
