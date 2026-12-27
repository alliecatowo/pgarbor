# More bundled extensions (CAT-EXT-05)

`unaccent`, `dict_int` and `dict_xsyn` are bundled. A text search template of an extension is one whose
`lexize` is a `LANGUAGE c` function named in `tslex::Template::of_extension_symbol`. A dictionary's
answer may be a filter (`Lexeme::filter`): the dictionaries after it see that text. `unaccent.rules` and
`xsyn_sample.rules` are compiled in like the other `tsearch_data` files.
