# pgarbor-types: word boundaries and general categories for initcap under ICU

`initcap()` under an ICU collation titlecases the words of UAX #29, as `u_strToTitle` does. `pgarbor-types`
now depends on `unicode-segmentation` (word boundaries) and `icu_properties` (general categories). Both were
already in `Cargo.lock`.
