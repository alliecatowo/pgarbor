# Combined VACUUM and ANALYZE maintenance

`MaintenanceKind::VacuumAnalyze` dispatches both existing maintenance operations and retains the VACUUM command tag and transaction restrictions. The verbose notices identify each eligible phase independently, including ANALYZE on a partitioned parent.
