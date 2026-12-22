# SSI reader reclamation

Completed SSI transactions with no writes retain their predicate reads until no overlapping active transaction in the same scope can write. Active read-only transactions still pin committed writer history, but cannot pin other completed readers. Reclamation considers each completed transaction rather than stopping at a retained writer earlier in commit order.
