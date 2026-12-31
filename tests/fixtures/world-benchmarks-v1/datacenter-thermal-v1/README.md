# Benchmark 4: `datacenter-thermal-v1` (Cyber-Physical Cooling Failover)

Domain-independent industrial benchmark validating Rena ON-HDS on non-narrative infrastructure control:

1. **Open Dimensional Algebra**: Composite `degC/(kilowatt*hour)` multiplied by `kilowatt` checked against `degC/hour`.
2. **Dynamic Topology Reconfiguration**: Faulting `dc:LoopPrimary` drops active cooling immediately (`dT/dt = +10 degC/h`, crossing `85 degC` `ThermalShutdown` analytically at `4.000h`); `BeamHybridPlanner` discovers `ActivateBackupLoop(LoopBackup)` to stabilize thermal rise at `+1 degC/h` (`51.0 degC <= 60.0 degC` over `6h`).
3. **Belnap `Truth4::Conflict` & Non-Interference**: Conflicting sensor observation (`T`) and alarm report (`F`) yield `Conflict` for `dc:OpsLead`, invariant to `cog:worldTruth` flips.
4. **Disk RDF Persistence & Tier-2 Patch Validation**: State & committed event graph persist via `RdfWorldStore<DiskDataset>` and survive reopen + native SPARQL queries; valid `EmergencyPassiveVent` patch passes 3-stage probe while unit-mismatched patch is rejected safely.
