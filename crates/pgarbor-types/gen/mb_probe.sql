CREATE FUNCTION fwd(enc text, b bytea) RETURNS text LANGUAGE plpgsql AS $f$ BEGIN RETURN encode(convert(b, enc, 'UTF8'), 'hex'); EXCEPTION WHEN others THEN RETURN NULL; END $f$;
CREATE FUNCTION rev(enc text, cp int) RETURNS text LANGUAGE plpgsql AS $f$ BEGIN RETURN encode(convert(convert_to(chr(cp), 'UTF8'), 'UTF8', enc), 'hex'); EXCEPTION WHEN others THEN RETURN NULL; END $f$;
SELECT 'F', enc, hx, out FROM (SELECT enc, encode(b, 'hex') AS hx, fwd(enc, b) AS out FROM (
  SELECT e.enc, decode(lpad(to_hex(x), 4, '0'), 'hex') AS b FROM unnest(array['EUC_JP','EUC_CN','EUC_KR','EUC_TW','SJIS','BIG5','GBK','UHC','JOHAB']) e(enc), generate_series(32896, 65535) x
  UNION ALL SELECT e.enc, decode(to_hex(x), 'hex') FROM unnest(array['EUC_JP','EUC_CN','EUC_KR','EUC_TW','SJIS','BIG5','GBK','UHC','JOHAB']) e(enc), generate_series(128, 255) x
  UNION ALL SELECT 'EUC_JP', decode('8f' || to_hex(a) || to_hex(b), 'hex') FROM generate_series(161, 254) a, generate_series(161, 254) b
  UNION ALL SELECT 'EUC_TW', decode('8e' || to_hex(a) || to_hex(b) || to_hex(c), 'hex') FROM generate_series(161, 167) a, generate_series(161, 254) b, generate_series(161, 254) c
  UNION ALL SELECT 'EUC_JP', decode('8e' || to_hex(a), 'hex') FROM generate_series(128, 255) a
) c) s WHERE out IS NOT NULL
UNION ALL
SELECT 'R', enc, cp::text, out FROM (SELECT enc, cp, rev(enc, cp) AS out FROM unnest(array['EUC_JP','EUC_CN','EUC_KR','EUC_TW','SJIS','BIG5','GBK','UHC','JOHAB']) e(enc), generate_series(1, 65535) cp WHERE cp NOT BETWEEN 55296 AND 57343) s WHERE out IS NOT NULL;
