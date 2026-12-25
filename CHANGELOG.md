# Changelog

## [0.14.13](https://github.com/yusukensanta/snowmock/compare/v0.14.12...v0.14.13) (2026-12-25)


### Bug Fixes

* **sql:** write quoted identifiers out so that they read back the same ([#397](https://github.com/yusukensanta/snowmock/issues/397)) ([58e1e3d](https://github.com/yusukensanta/snowmock/commit/58e1e3d7824eb229642edb74409d6820b749cfe0))

## [0.14.12](https://github.com/yusukensanta/snowmock/compare/v0.14.11...v0.14.12) (2026-12-25)


### Bug Fixes

* **sql:** hide the tables inside a subquery without an alias ([#385](https://github.com/yusukensanta/snowmock/issues/385)) ([ec562ad](https://github.com/yusukensanta/snowmock/commit/ec562ad1c1aa63f11e86ef60aa432278edd7cb0b))

## [0.14.11](https://github.com/yusukensanta/snowmock/compare/v0.14.10...v0.14.11) (2026-12-24)


### Bug Fixes

* **sql:** a long or deep statement no longer stops the server ([#364](https://github.com/yusukensanta/snowmock/issues/364)) ([074aafb](https://github.com/yusukensanta/snowmock/commit/074aafbf4646753e34c76f1e29973859bf137dba))

## [0.14.10](https://github.com/yusukensanta/snowmock/compare/v0.14.9...v0.14.10) (2026-12-24)


### Bug Fixes

* **exec:** plan nested COALESCE, NVL, NVL2 and BETWEEN once per level ([#376](https://github.com/yusukensanta/snowmock/issues/376)) ([7a7a8a5](https://github.com/yusukensanta/snowmock/commit/7a7a8a5d2fced721ee9461de29a1848047817cb3))

## [0.14.9](https://github.com/yusukensanta/snowmock/compare/v0.14.8...v0.14.9) (2026-12-24)


### Bug Fixes

* **exec:** keep every join condition when joins are reordered ([#365](https://github.com/yusukensanta/snowmock/issues/365)) ([5211693](https://github.com/yusukensanta/snowmock/commit/5211693af46302ffc0726716dd9b94a559d6ef62))

## [0.14.8](https://github.com/yusukensanta/snowmock/compare/v0.14.7...v0.14.8) (2026-12-23)


### Bug Fixes

* **sql:** USING and NATURAL joins merge the key as Snowflake does ([#353](https://github.com/yusukensanta/snowmock/issues/353)) ([82b6652](https://github.com/yusukensanta/snowmock/commit/82b66522747cc688aea73f5863d7815b33947cf5))

## [0.14.7](https://github.com/yusukensanta/snowmock/compare/v0.14.6...v0.14.7) (2026-12-23)


### Bug Fixes

* **exec:** conditions that can fail read only the rows before them keep ([#322](https://github.com/yusukensanta/snowmock/issues/322)) ([d4ad688](https://github.com/yusukensanta/snowmock/commit/d4ad688cc13befb433021cfcbca19485f0266dd6))

## [0.14.6](https://github.com/yusukensanta/snowmock/compare/v0.14.5...v0.14.6) (2026-12-23)


### Bug Fixes

* **sql:** USING reads unquoted column names in upper case ([#348](https://github.com/yusukensanta/snowmock/issues/348)) ([5a2eb0d](https://github.com/yusukensanta/snowmock/commit/5a2eb0dc6a4db85888086330d3c9060f9a07facc)), closes [#344](https://github.com/yusukensanta/snowmock/issues/344)

## [0.14.5](https://github.com/yusukensanta/snowmock/compare/v0.14.4...v0.14.5) (2026-12-23)


### Bug Fixes

* **exec:** correlated subqueries tell same-named columns apart ([#343](https://github.com/yusukensanta/snowmock/issues/343)) ([cb671bb](https://github.com/yusukensanta/snowmock/commit/cb671bb3ffcb29f860a0dcd441ad3f935e80438a))

## [0.14.4](https://github.com/yusukensanta/snowmock/compare/v0.14.3...v0.14.4) (2026-12-23)


### Bug Fixes

* **exec:** conditions without a column stay above a grand total ([#337](https://github.com/yusukensanta/snowmock/issues/337)) ([5d7b91b](https://github.com/yusukensanta/snowmock/commit/5d7b91b28bdfb10f5bce4a913f81c55f8c4144c9))

## [0.14.3](https://github.com/yusukensanta/snowmock/compare/v0.14.2...v0.14.3) (2026-12-23)


### Bug Fixes

* **exec:** correlated subqueries over set operations compare one number type ([#331](https://github.com/yusukensanta/snowmock/issues/331)) ([2e4bf8d](https://github.com/yusukensanta/snowmock/commit/2e4bf8d5df8cd9cec56b12129e4c4bc6022a4039))

## [0.14.2](https://github.com/yusukensanta/snowmock/compare/v0.14.1...v0.14.2) (2026-12-23)


### Bug Fixes

* **exec:** columns of nested unions are matched by position ([#327](https://github.com/yusukensanta/snowmock/issues/327)) ([523ea66](https://github.com/yusukensanta/snowmock/commit/523ea661d966ab5cd74fd926241dd480ce70470b))

## [0.14.1](https://github.com/yusukensanta/snowmock/compare/v0.14.0...v0.14.1) (2026-12-23)


### Bug Fixes

* **exec:** SUM, MIN, MAX and COUNT(DISTINCT) of constants count the rows of joins and unions ([#323](https://github.com/yusukensanta/snowmock/issues/323)) ([e99c969](https://github.com/yusukensanta/snowmock/commit/e99c969ba7101b371226f365297e84975228fddf))

## [0.14.0](https://github.com/yusukensanta/snowmock/compare/v0.13.2...v0.14.0) (2026-12-23)


### Features

* **exec:** date part functions follow the session's week parameters and time zone ([#305](https://github.com/yusukensanta/snowmock/issues/305)) ([13c3ca3](https://github.com/yusukensanta/snowmock/commit/13c3ca39b1357e66ae1d3a38a389e4de461cbdf6))

## [0.13.2](https://github.com/yusukensanta/snowmock/compare/v0.13.1...v0.13.2) (2026-12-23)


### Bug Fixes

* **exec:** correlated subqueries group by the converted value ([#316](https://github.com/yusukensanta/snowmock/issues/316)) ([0afabc7](https://github.com/yusukensanta/snowmock/commit/0afabc71422827cdbad89c5cf665e1e3a5e5386e))

## [0.13.1](https://github.com/yusukensanta/snowmock/compare/v0.13.0...v0.13.1) (2026-12-23)


### Bug Fixes

* **exec:** casts between TIMESTAMP_LTZ and zoneless types use the session time zone ([#297](https://github.com/yusukensanta/snowmock/issues/297)) ([44987a7](https://github.com/yusukensanta/snowmock/commit/44987a73ca9cf713589c0a2e62c464fa62ce2921))

## [0.13.0](https://github.com/yusukensanta/snowmock/compare/v0.12.0...v0.13.0) (2026-12-22)


### Features

* **exec:** DATE_TRUNC, DAYOFWEEK, WEEK and YEAROFWEEK follow the session's week parameters ([#292](https://github.com/yusukensanta/snowmock/issues/292)) ([c42b849](https://github.com/yusukensanta/snowmock/commit/c42b8496d37fdc7095c5f3c246d20a8e962956a4))
* **infra:** release watcher for Snowflake releases and drivers ([#288](https://github.com/yusukensanta/snowmock/issues/288)) ([01d0516](https://github.com/yusukensanta/snowmock/commit/01d0516a1dd34a7cf9a81f2abe139b6231e6b36b))


### Bug Fixes

* **exec:** CONCAT, CONCAT_WS, GREATEST and LEAST return NULL for a NULL argument ([#289](https://github.com/yusukensanta/snowmock/issues/289)) ([5df9152](https://github.com/yusukensanta/snowmock/commit/5df9152c43cd3d7a4942a0686f36a1bf6d68a442))

## [0.12.0](https://github.com/yusukensanta/snowmock/compare/v0.11.0...v0.12.0) (2026-12-22)


### Features

* **exec:** ABS, CEIL and FLOOR over a string give a FLOAT ([#243](https://github.com/yusukensanta/snowmock/issues/243)) ([#265](https://github.com/yusukensanta/snowmock/issues/265)) ([b640d04](https://github.com/yusukensanta/snowmock/commit/b640d04348ff72c43019d1c6a843c0ce1c0b76f5))
* **exec:** CEIL and FLOOR with a scale ([#243](https://github.com/yusukensanta/snowmock/issues/243)) ([#262](https://github.com/yusukensanta/snowmock/issues/262)) ([86d5539](https://github.com/yusukensanta/snowmock/commit/86d55392cddaa0a864608b8a4352a80813315cfa))
* **exec:** CEIL/FLOOR of a string or FLOAT with a scale ([#279](https://github.com/yusukensanta/snowmock/issues/279)) ([8d77c08](https://github.com/yusukensanta/snowmock/commit/8d77c088b8ddb4fb5e30ea1f49c0735c35a3186f))
* **exec:** CEIL/FLOOR with a negative scale or a scale from a cast or column ([#275](https://github.com/yusukensanta/snowmock/issues/275)) ([665e253](https://github.com/yusukensanta/snowmock/commit/665e253ddc9890e013e19a59f8243c3cc701d5a8))
* **exec:** CEIL/FLOOR with a NULL or fractional scale, exact cuts ([#281](https://github.com/yusukensanta/snowmock/issues/281)) ([18c974c](https://github.com/yusukensanta/snowmock/commit/18c974cef44280b63d31f5fda72521b2f4e01fd1))
* **exec:** CEIL/FLOOR with a place far below the digits: 100050 and 001040 ([#280](https://github.com/yusukensanta/snowmock/issues/280)) ([#282](https://github.com/yusukensanta/snowmock/issues/282)) ([5cbe555](https://github.com/yusukensanta/snowmock/commit/5cbe55536848b5abe660fecd18f108213968d40f))
* **exec:** result lengths for INITCAP, REVERSE, SPLIT_PART, REGEXP_REPLACE and TRANSLATE ([#261](https://github.com/yusukensanta/snowmock/issues/261)) ([a6381f3](https://github.com/yusukensanta/snowmock/commit/a6381f3f52ca490f2430471ba0207cca8d1bd46f))
* **exec:** result sizes of CHR, CONCAT_WS, TO_CHAR and binary concatenation ([#284](https://github.com/yusukensanta/snowmock/issues/284)) ([f24b47e](https://github.com/yusukensanta/snowmock/commit/f24b47e56832c924ea98ec4626f07c37319f3064))
* **exec:** Snowflake result types for ABS, unary plus, SIGN, CEIL and FLOOR ([#244](https://github.com/yusukensanta/snowmock/issues/244)) ([02de7f6](https://github.com/yusukensanta/snowmock/commit/02de7f6d0ab65e44583528117db400b73b5a0b31))
* **exec:** TRUNC to WEEK starts the week on the session's WEEK_START ([#256](https://github.com/yusukensanta/snowmock/issues/256)) ([daab62d](https://github.com/yusukensanta/snowmock/commit/daab62d9bf661b9ff342e508d850e56a3114e5c4)), closes [#223](https://github.com/yusukensanta/snowmock/issues/223)
* **service:** ALTER SESSION SET and UNSET ([#285](https://github.com/yusukensanta/snowmock/issues/285)) ([1eeaed3](https://github.com/yusukensanta/snowmock/commit/1eeaed3565a98a35f3d499e3557919a629c7efa6))
* **service:** GETVARIABLE computed argument, SET error positions, SHOW SCHEMA VARIABLES columns ([#246](https://github.com/yusukensanta/snowmock/issues/246)) ([3b34146](https://github.com/yusukensanta/snowmock/commit/3b341461c9ecebb42a3294c0c129a94eeddf20f8))


### Bug Fixes

* **exec:** arithmetic over a string column reads it as NUMBER(18,5) or FLOAT ([#257](https://github.com/yusukensanta/snowmock/issues/257)) ([#269](https://github.com/yusukensanta/snowmock/issues/269)) ([9575e4d](https://github.com/yusukensanta/snowmock/commit/9575e4d2390e947146d9df3d7ed3eb3189809ce4))
* **exec:** COALESCE, NVL, IFNULL and NVL2 result types and nullability ([#258](https://github.com/yusukensanta/snowmock/issues/258)) ([#271](https://github.com/yusukensanta/snowmock/issues/271)) ([6079d6f](https://github.com/yusukensanta/snowmock/commit/6079d6f5dfc9d02bca11d40882fac33b00b5ff3e))
* **exec:** REPEAT with a fractional count and ROUND/TRUNC scale of -38 or lower ([#252](https://github.com/yusukensanta/snowmock/issues/252)) ([4717a08](https://github.com/yusukensanta/snowmock/commit/4717a08c6da8b0d3b78a2f9024c32c81971f8f2a))
* **exec:** ROUND and TRUNC over a string column or FLOAT scale ([#218](https://github.com/yusukensanta/snowmock/issues/218), [#220](https://github.com/yusukensanta/snowmock/issues/220)) ([#259](https://github.com/yusukensanta/snowmock/issues/259)) ([d217e6c](https://github.com/yusukensanta/snowmock/commit/d217e6c95527456f90966a6ea74e591cda482985))
* **sql:** reject a sign directly before another sign over a number ([#263](https://github.com/yusukensanta/snowmock/issues/263)) ([a133f3f](https://github.com/yusukensanta/snowmock/commit/a133f3f89d1a2bf0b83d0ae7521f03482ca3b9f3))
* **sql:** unary minus over a string column or expression is a FLOAT ([#268](https://github.com/yusukensanta/snowmock/issues/268)) ([#270](https://github.com/yusukensanta/snowmock/issues/270)) ([4f7e4bd](https://github.com/yusukensanta/snowmock/commit/4f7e4bd7e51484339ccc9e4892e56ca12e9462c0))
* **sql:** wildcards over subqueries and CTEs that repeat a name, GROUP BY and outer references to repeated names ([#250](https://github.com/yusukensanta/snowmock/issues/250)) ([9eca5fa](https://github.com/yusukensanta/snowmock/commit/9eca5fa231cff2c9c051e1b6ff6f3e7065cc790e))

## [0.11.0](https://github.com/yusukensanta/snowmock/compare/v0.10.3...v0.11.0) (2026-12-19)


### Features

* **exec:** CURRENT_TIMESTAMP(p), LOCALTIMESTAMP, GETDATE, SYSTIMESTAMP and SYSDATE ([#148](https://github.com/yusukensanta/snowmock/issues/148)) ([3b3504f](https://github.com/yusukensanta/snowmock/commit/3b3504ffaa22d99016c1840f3640b61153c0af66))
* **exec:** DECODE is a conditional planned as a CASE ([#193](https://github.com/yusukensanta/snowmock/issues/193)) ([#226](https://github.com/yusukensanta/snowmock/issues/226)) ([d4c8382](https://github.com/yusukensanta/snowmock/commit/d4c83826d9e0565bfba6b0964e4e0937cadf5638))
* **exec:** FLOAT and string integer arguments, compile-time checks and remaining error codes ([#183](https://github.com/yusukensanta/snowmock/issues/183)) ([#238](https://github.com/yusukensanta/snowmock/issues/238)) ([f70210e](https://github.com/yusukensanta/snowmock/commit/f70210ea47b766b42796e21fe4b4f990426ca04c))
* **exec:** IFF planned as CASE with Snowflake's result types ([#174](https://github.com/yusukensanta/snowmock/issues/174)) ([f8b99cd](https://github.com/yusukensanta/snowmock/commit/f8b99cd6c89bbe6921ba83da75a8a359f950a053)), closes [#150](https://github.com/yusukensanta/snowmock/issues/150)
* **exec:** scalar function results are nullable only when an argument is ([#152](https://github.com/yusukensanta/snowmock/issues/152)) ([#234](https://github.com/yusukensanta/snowmock/issues/234)) ([4fe9fe8](https://github.com/yusukensanta/snowmock/commit/4fe9fe8b6e8bb485d0c491ad9422c791693e3dca))
* **exec:** string functions have Snowflake's result lengths ([#227](https://github.com/yusukensanta/snowmock/issues/227)) ([f66f402](https://github.com/yusukensanta/snowmock/commit/f66f402489dc321f46df085d57b82e2d0f061f2d))
* **exec:** TRUNC and TRUNCATE cut a date, time or timestamp to a part ([#224](https://github.com/yusukensanta/snowmock/issues/224)) ([d960453](https://github.com/yusukensanta/snowmock/commit/d960453d7f5dce3c38784001b2bfe2b2a5befce2))
* **exec:** UNION and recursive CTE columns have Snowflake's types ([#165](https://github.com/yusukensanta/snowmock/issues/165)) ([#229](https://github.com/yusukensanta/snowmock/issues/229)) ([54e2f92](https://github.com/yusukensanta/snowmock/commit/54e2f9241babef87ff541ddec1b48555e938bcb6))
* **service:** session variables in expressions and queries, SET from expressions and queries ([#242](https://github.com/yusukensanta/snowmock/issues/242)) ([272435d](https://github.com/yusukensanta/snowmock/commit/272435de1a3de2a82f3e80a9d3039542853cc97e))
* **service:** session variables with SET, UNSET, SHOW VARIABLES and $name ([#232](https://github.com/yusukensanta/snowmock/issues/232)) ([e3382f1](https://github.com/yusukensanta/snowmock/commit/e3382f177f21f5582ecb88d148145ce587cb15de))
* **sql:** repeated result names are ambiguous to reference; wildcards may repeat them ([#235](https://github.com/yusukensanta/snowmock/issues/235)) ([0666a12](https://github.com/yusukensanta/snowmock/commit/0666a12c2124c26837747e6247d80593eee7551e))
* **sql:** support * RENAME and t.* RENAME over a plain table ([#208](https://github.com/yusukensanta/snowmock/issues/208)) ([655af81](https://github.com/yusukensanta/snowmock/commit/655af81b3c648e986038b3a82d8102b354d75eaf))


### Bug Fixes

* **catalog:** error codes recorded from Snowflake for invalid values ([#131](https://github.com/yusukensanta/snowmock/issues/131)) ([5eeb147](https://github.com/yusukensanta/snowmock/commit/5eeb147569b8053b53bec0a96ce037e05522e9a7))
* **catalog:** parameter rules shared by DDL and login ([#135](https://github.com/yusukensanta/snowmock/issues/135)) ([5729086](https://github.com/yusukensanta/snowmock/commit/5729086a84ad9a52fb116a35d90992ee6560ea10))
* **catalog:** SHOW EVENT ROUTING TABLES rejects STARTS WITH and LIMIT ([#209](https://github.com/yusukensanta/snowmock/issues/209)) ([89398dd](https://github.com/yusukensanta/snowmock/commit/89398dda640e7f1fe295b7784469d8309f0ee445)), closes [#132](https://github.com/yusukensanta/snowmock/issues/132)
* **exec:** `||` and CONCAT fail past Snowflake's longest string ([#206](https://github.com/yusukensanta/snowmock/issues/206)) ([f9af7f9](https://github.com/yusukensanta/snowmock/commit/f9af7f938c2b9f9dda3af023990dddcb2c82d9f1)), closes [#202](https://github.com/yusukensanta/snowmock/issues/202)
* **exec:** accept TRUNCATE as TRUNC ([#199](https://github.com/yusukensanta/snowmock/issues/199)) ([2ef8418](https://github.com/yusukensanta/snowmock/commit/2ef8418b7df8d590797db871485a4634766b9f7b)), closes [#185](https://github.com/yusukensanta/snowmock/issues/185)
* **exec:** arithmetic converts string literals and rejects booleans as Snowflake does ([#215](https://github.com/yusukensanta/snowmock/issues/215)) ([8026314](https://github.com/yusukensanta/snowmock/commit/80263143e921252830c7fff9f549a61341e8613a))
* **exec:** CASE number branches take the same result type as IFF ([#175](https://github.com/yusukensanta/snowmock/issues/175)) ([#216](https://github.com/yusukensanta/snowmock/issues/216)) ([9eea924](https://github.com/yusukensanta/snowmock/commit/9eea924d658a1af8c0e31c0f326abf3faf80291c))
* **exec:** casts to NUMBER, INT and FLOAT round and fail as Snowflake does ([#157](https://github.com/yusukensanta/snowmock/issues/157)) ([92e0060](https://github.com/yusukensanta/snowmock/commit/92e00601aef834f5ec4a5420f7c26c622c46dc03))
* **exec:** casts to TIME take the target's scale ([#190](https://github.com/yusukensanta/snowmock/issues/190)) ([ac85e06](https://github.com/yusukensanta/snowmock/commit/ac85e06ade21da595b770e082698eb7c0721d93a)), closes [#187](https://github.com/yusukensanta/snowmock/issues/187)
* **exec:** casts to TIMESTAMP_NTZ(n) and TIMESTAMP_LTZ(n) take their scale ([#162](https://github.com/yusukensanta/snowmock/issues/162)) ([#213](https://github.com/yusukensanta/snowmock/issues/213)) ([89eb5d2](https://github.com/yusukensanta/snowmock/commit/89eb5d20f85cde59a4063bc1b82900a75091c65a))
* **exec:** casts to TIMESTAMP_TZ keep the offset and take their scale ([#214](https://github.com/yusukensanta/snowmock/issues/214)) ([#222](https://github.com/yusukensanta/snowmock/issues/222)) ([7d6de60](https://github.com/yusukensanta/snowmock/commit/7d6de60f11e90eff2f0547103fd61071f58f6683))
* **exec:** CURRENT_DATE in the session time zone ([#189](https://github.com/yusukensanta/snowmock/issues/189)) ([3f10ba2](https://github.com/yusukensanta/snowmock/commit/3f10ba2ab7a48f7f0509796430ddaf236e7f9657)), closes [#186](https://github.com/yusukensanta/snowmock/issues/186)
* **exec:** CURRENT_TIME and LOCALTIME in the session time zone ([#181](https://github.com/yusukensanta/snowmock/issues/181)) ([fccb732](https://github.com/yusukensanta/snowmock/commit/fccb73254d6631921b77190aeebe8d2f30a9108b)), closes [#147](https://github.com/yusukensanta/snowmock/issues/147)
* **exec:** current-time functions use snowmock's clock ([#178](https://github.com/yusukensanta/snowmock/issues/178)) ([c85523e](https://github.com/yusukensanta/snowmock/commit/c85523e6ce83e51a5f855e15187586e456e197fc)), closes [#140](https://github.com/yusukensanta/snowmock/issues/140)
* **exec:** LAG and LEAD accept a default that is not a literal ([#210](https://github.com/yusukensanta/snowmock/issues/210)) ([d204987](https://github.com/yusukensanta/snowmock/commit/d2049876fed5bb7bc3d93c62eda46b6cea993c18))
* **exec:** lengths and scales across set operations and conditional expressions ([#195](https://github.com/yusukensanta/snowmock/issues/195)) ([d51d188](https://github.com/yusukensanta/snowmock/commit/d51d1888347c62ff6b19da1a2942d712c8188dfb))
* **exec:** number cast overflow fails with 100046 ([#176](https://github.com/yusukensanta/snowmock/issues/176)) ([#211](https://github.com/yusukensanta/snowmock/issues/211)) ([3078e3f](https://github.com/yusukensanta/snowmock/commit/3078e3f5f7f263f0008b8e6fd911abee4189b043))
* **exec:** number literals and arithmetic typed and rounded as Snowflake does ([#161](https://github.com/yusukensanta/snowmock/issues/161)) ([c037928](https://github.com/yusukensanta/snowmock/commit/c037928e4c0fb21bc8b62cc929aac61b1ef12608)), closes [#109](https://github.com/yusukensanta/snowmock/issues/109)
* **exec:** NUMBER values as integer arguments of string and math functions ([#179](https://github.com/yusukensanta/snowmock/issues/179)) ([a6edc1a](https://github.com/yusukensanta/snowmock/commit/a6edc1ace75b9b4817668e5d68a78e8d2eedfc5a)), closes [#156](https://github.com/yusukensanta/snowmock/issues/156)
* **exec:** read partitions written before ADD COLUMN by column id ([#155](https://github.com/yusukensanta/snowmock/issues/155)) ([8cfffa4](https://github.com/yusukensanta/snowmock/commit/8cfffa4adfb291dea3a28ba11e767d70a5912658)), closes [#153](https://github.com/yusukensanta/snowmock/issues/153)
* **exec:** recursive CTEs widen number columns to NUMBER(38,s) ([#166](https://github.com/yusukensanta/snowmock/issues/166)) ([57d975d](https://github.com/yusukensanta/snowmock/commit/57d975d13c8ce85b05adde26f5447f94a072ebfc))
* **exec:** REPEAT, LPAD and RPAD stop at Snowflake's longest string ([#203](https://github.com/yusukensanta/snowmock/issues/203)) ([25d2e50](https://github.com/yusukensanta/snowmock/commit/25d2e50bd2adeece26ac3aaa2d04e95fbdf40782))
* **exec:** report result nullability from NOT NULL columns ([#154](https://github.com/yusukensanta/snowmock/issues/154)) ([3edab74](https://github.com/yusukensanta/snowmock/commit/3edab744fc76afee363a5d2bf0edf5e5a7ac85f5)), closes [#109](https://github.com/yusukensanta/snowmock/issues/109)
* **exec:** ROUND, TRUNC and TRUNCATE have Snowflake's result types ([#197](https://github.com/yusukensanta/snowmock/issues/197)) ([#217](https://github.com/yusukensanta/snowmock/issues/217)) ([611fbb0](https://github.com/yusukensanta/snowmock/commit/611fbb06fa622439aa6c996a304d857d9dd8837c))
* **exec:** string and binary casts keep and check their length ([#158](https://github.com/yusukensanta/snowmock/issues/158)) ([642b87e](https://github.com/yusukensanta/snowmock/commit/642b87e218e81fb9dbf9cb80ca181cdef7c1638c)), closes [#109](https://github.com/yusukensanta/snowmock/issues/109)
* **exec:** string and binary literals keep their length in table queries ([#164](https://github.com/yusukensanta/snowmock/issues/164)) ([7ba266e](https://github.com/yusukensanta/snowmock/commit/7ba266ed46cec79062be53375f69a61cc9fe3a90))
* **exec:** SUBSTR, LEFT and RIGHT take negative arguments as Snowflake does ([#201](https://github.com/yusukensanta/snowmock/issues/201)) ([1eee8a2](https://github.com/yusukensanta/snowmock/commit/1eee8a2d6970736d4b96755cd5d790a5c6403c36)), closes [#182](https://github.com/yusukensanta/snowmock/issues/182)
* **exec:** SUBSTR, REPEAT, LPAD and RPAD evaluate their string once ([#205](https://github.com/yusukensanta/snowmock/issues/205)) ([4d17099](https://github.com/yusukensanta/snowmock/commit/4d1709942e887c230d3037b267c112349c90bda4)), closes [#204](https://github.com/yusukensanta/snowmock/issues/204)
* **exec:** SUM and AVG have Snowflake's result types, and AVG of an integer works ([#212](https://github.com/yusukensanta/snowmock/issues/212)) ([7aa1f99](https://github.com/yusukensanta/snowmock/commit/7aa1f9935e5c0ac531489535a95c732ffb7f6e98))
* **exec:** type CURRENT_TIMESTAMP as TIMESTAMP_LTZ ([#141](https://github.com/yusukensanta/snowmock/issues/141)) ([4c627fa](https://github.com/yusukensanta/snowmock/commit/4c627faf0a57e52b26e2ed0d56ee2eeab30dc266)), closes [#136](https://github.com/yusukensanta/snowmock/issues/136)
* **infra:** release commit updates Cargo.lock itself ([#171](https://github.com/yusukensanta/snowmock/issues/171)) ([8fdf8e5](https://github.com/yusukensanta/snowmock/commit/8fdf8e5829b3de8326a2116002d265371be321e0))
* **infra:** resolve insta snapshots against the current checkout ([#170](https://github.com/yusukensanta/snowmock/issues/170)) ([4184e1f](https://github.com/yusukensanta/snowmock/commit/4184e1f2eab51d240b88d750bf645942724e6ce9))
* **server:** report the session's TIMEZONE so drivers render LTZ in it ([#137](https://github.com/yusukensanta/snowmock/issues/137)) ([2d54baa](https://github.com/yusukensanta/snowmock/commit/2d54baaf0fb2be0469a3443097d3f04138c551dc)), closes [#103](https://github.com/yusukensanta/snowmock/issues/103)
* **sql:** let a result repeat a column name ([#144](https://github.com/yusukensanta/snowmock/issues/144)) ([99a1a46](https://github.com/yusukensanta/snowmock/commit/99a1a467ef03e39c9e327cd4ea7519a4a9d965b7)), closes [#139](https://github.com/yusukensanta/snowmock/issues/139)
* **sql:** name a VALUES table's columns COLUMN1, COLUMN2, … ([#200](https://github.com/yusukensanta/snowmock/issues/200)) ([#207](https://github.com/yusukensanta/snowmock/issues/207)) ([8973f73](https://github.com/yusukensanta/snowmock/commit/8973f7350a63efac899c8607fbfa1b6bd3df93b4))
* **sql:** name computed columns from the statement text ([#188](https://github.com/yusukensanta/snowmock/issues/188)) ([d8a7fcc](https://github.com/yusukensanta/snowmock/commit/d8a7fccbbdcddc6775c2b0fb45719eb32cadc589)), closes [#149](https://github.com/yusukensanta/snowmock/issues/149)
* **sql:** resolve qualified wildcards like other names ([#146](https://github.com/yusukensanta/snowmock/issues/146)) ([3b52526](https://github.com/yusukensanta/snowmock/commit/3b525262824b63a393a90ef2b51cc3b024d638b1)), closes [#143](https://github.com/yusukensanta/snowmock/issues/143)
* **sql:** SHOW EVENT ROUTING TABLES rejects IN as Snowflake does ([#133](https://github.com/yusukensanta/snowmock/issues/133)) ([99e221a](https://github.com/yusukensanta/snowmock/commit/99e221a82907e079f72787bb7181c700258bdc29))


### Performance Improvements

* **infra:** line-tables-only debuginfo for dependencies in dev builds ([#169](https://github.com/yusukensanta/snowmock/issues/169)) ([b4aa1ee](https://github.com/yusukensanta/snowmock/commit/b4aa1ee8e3719b33cccd57a7ec409496c6bc037a)), closes [#167](https://github.com/yusukensanta/snowmock/issues/167)

## [0.10.3](https://github.com/yusukensanta/snowmock/compare/v0.10.2...v0.10.3) (2026-12-14)


### Bug Fixes

* **catalog:** is_nested and allowed_interfaces values recorded from Snowflake ([#124](https://github.com/yusukensanta/snowmock/issues/124)) ([aeca4dd](https://github.com/yusukensanta/snowmock/commit/aeca4dd39292ee189b2321c64ec09e0a65a32dd7))
* **catalog:** parse login parameters as Snowflake does ([#126](https://github.com/yusukensanta/snowmock/issues/126)) ([1033b72](https://github.com/yusukensanta/snowmock/commit/1033b72b9d64ecfa47037e4cfff83ec5de469ce0))
* **server:** statementTypeIds recorded for every supported statement ([#128](https://github.com/yusukensanta/snowmock/issues/128)) ([99e164b](https://github.com/yusukensanta/snowmock/commit/99e164b1f36c9063b97112ca2e7fe839eb9e9470)), closes [#116](https://github.com/yusukensanta/snowmock/issues/116)
* **sql:** unary sign errors and 001067 text recorded from Snowflake ([#127](https://github.com/yusukensanta/snowmock/issues/127)) ([eb8db5d](https://github.com/yusukensanta/snowmock/commit/eb8db5d2e86764164aad3754e203aebb23678200))

## [0.10.2](https://github.com/yusukensanta/snowmock/compare/v0.10.1...v0.10.2) (2026-12-14)


### Bug Fixes

* **registry:** SHOW/DESCRIBE columns recorded from Snowflake ([#117](https://github.com/yusukensanta/snowmock/issues/117)) ([98a5590](https://github.com/yusukensanta/snowmock/commit/98a5590a7a4a3dcf5da058012fe825044c234a72)), closes [#97](https://github.com/yusukensanta/snowmock/issues/97)

## [0.10.1](https://github.com/yusukensanta/snowmock/compare/v0.10.0...v0.10.1) (2026-12-14)


### Bug Fixes

* **catalog:** object scopes recorded from Snowflake ([#110](https://github.com/yusukensanta/snowmock/issues/110)) ([9573c69](https://github.com/yusukensanta/snowmock/commit/9573c69b4526fa88423996cb23acb6b15efbcd54)), closes [#98](https://github.com/yusukensanta/snowmock/issues/98)
* **server:** report Snowflake's statementTypeId per statement kind ([#111](https://github.com/yusukensanta/snowmock/issues/111)) ([85dc474](https://github.com/yusukensanta/snowmock/commit/85dc474901043a989936a8a37e5767c6b21b582b)), closes [#99](https://github.com/yusukensanta/snowmock/issues/99)
* **sql:** type numeric literals by value as Snowflake does ([#108](https://github.com/yusukensanta/snowmock/issues/108)) ([535ba7c](https://github.com/yusukensanta/snowmock/commit/535ba7c58fbd28ee4ed822ff30aba9daccdaf574)), closes [#93](https://github.com/yusukensanta/snowmock/issues/93)

## [0.10.0](https://github.com/yusukensanta/snowmock/compare/v0.9.0...v0.10.0) (2026-12-13)


### Features

* **service:** apply session parameters sent at login ([#100](https://github.com/yusukensanta/snowmock/issues/100)) ([b2d024a](https://github.com/yusukensanta/snowmock/commit/b2d024a065293fac5d29c34c308a19a3f6ff4529)), closes [#95](https://github.com/yusukensanta/snowmock/issues/95)


### Bug Fixes

* **catalog:** add the five CLIENT_* parameters Snowflake lists ([#96](https://github.com/yusukensanta/snowmock/issues/96)) ([7eb7100](https://github.com/yusukensanta/snowmock/commit/7eb7100e23d19e252d08d0e8237e9c03410f7e99)), closes [#94](https://github.com/yusukensanta/snowmock/issues/94)

## [0.9.0](https://github.com/yusukensanta/snowmock/compare/v0.8.0...v0.9.0) (2026-12-13)


### Features

* **server:** honour describeOnly requests ([#87](https://github.com/yusukensanta/snowmock/issues/87)) ([677e255](https://github.com/yusukensanta/snowmock/commit/677e2556da394aabfe29b4717d60736b9c42cb70))


### Bug Fixes

* **deps:** update dependency snowflake-connector-python to v5.4.0 ([#90](https://github.com/yusukensanta/snowmock/issues/90)) ([f210138](https://github.com/yusukensanta/snowmock/commit/f21013821cdce7b3dd695ed28ce73c886ca3b3c9))
* **server:** report a stage binding threshold no driver reaches ([#92](https://github.com/yusukensanta/snowmock/issues/92)) ([844b267](https://github.com/yusukensanta/snowmock/commit/844b267e1acd2c61e037d5d880def01a9406f108)), closes [#86](https://github.com/yusukensanta/snowmock/issues/86)

## [0.8.0](https://github.com/yusukensanta/snowmock/compare/v0.7.0...v0.8.0) (2026-12-08)


### Features

* **exec:** prune micro-partitions with catalog statistics ([#79](https://github.com/yusukensanta/snowmock/issues/79)) ([0b5aa9a](https://github.com/yusukensanta/snowmock/commit/0b5aa9a57e5467d5e2005800219c5cc4a3476ba8)), closes [#78](https://github.com/yusukensanta/snowmock/issues/78)
* **sql:** binds in table statements and array binding ([#70](https://github.com/yusukensanta/snowmock/issues/70)) ([8fa8324](https://github.com/yusukensanta/snowmock/commit/8fa8324802611ec14218a9fa9092e708a9193c45)), closes [#68](https://github.com/yusukensanta/snowmock/issues/68)


### Bug Fixes

* **release:** thin LTO for release binaries ([#69](https://github.com/yusukensanta/snowmock/issues/69)) ([5830493](https://github.com/yusukensanta/snowmock/commit/583049337b7f64c9b5289284639fc89a7d2f9189))

## [0.7.0](https://github.com/yusukensanta/snowmock/compare/v0.6.0...v0.7.0) (2026-12-07)


### Features

* **exec:** INSERT and SELECT on tables over Parquet micro-partitions ([#64](https://github.com/yusukensanta/snowmock/issues/64)) ([1053a13](https://github.com/yusukensanta/snowmock/commit/1053a1326e041f6f1489e1a3bf4e946308ac9e3e))


### Bug Fixes

* **release:** build releases even when the lock file refresh lost the race ([#57](https://github.com/yusukensanta/snowmock/issues/57)) ([6ed478a](https://github.com/yusukensanta/snowmock/commit/6ed478af716f38f2c1230c8cda71ff93f1893f58))

## [0.6.0](https://github.com/yusukensanta/snowmock/compare/v0.5.0...v0.6.0) (2026-12-05)


### Features

* **catalog:** warehouses, roles and users at L2 ([#51](https://github.com/yusukensanta/snowmock/issues/51)) ([fe854b6](https://github.com/yusukensanta/snowmock/commit/fe854b6414c8287de4404caa505add338b268315))
* **service:** SHOW PARAMETERS and Terraform e2e for warehouse, role and user ([#55](https://github.com/yusukensanta/snowmock/issues/55)) ([41fa41a](https://github.com/yusukensanta/snowmock/commit/41fa41acf23c6a0120a46ae34ee5c459c546e3ec))

## [0.5.0](https://github.com/yusukensanta/snowmock/compare/v0.4.0...v0.5.0) (2026-12-05)


### Features

* **catalog:** generic L1 objects for 106 object types ([#48](https://github.com/yusukensanta/snowmock/issues/48)) ([e4eb1de](https://github.com/yusukensanta/snowmock/commit/e4eb1ded7e01159bcec57ecaade50721b7dbb0f2))
* **service:** bind variables in engine-free SELECTs ([#49](https://github.com/yusukensanta/snowmock/issues/49)) ([087adaa](https://github.com/yusukensanta/snowmock/commit/087adaa1d0827428434b9c5684af348f0c1c40ed)), closes [#40](https://github.com/yusukensanta/snowmock/issues/40)
* **xtask:** registry seed from Snowflake's llms.txt indexes ([#45](https://github.com/yusukensanta/snowmock/issues/45)) ([363bca0](https://github.com/yusukensanta/snowmock/commit/363bca03941b9fa6d48b5c05806db00a47fbe534)), closes [#5](https://github.com/yusukensanta/snowmock/issues/5)

## [0.4.0](https://github.com/yusukensanta/snowmock/compare/v0.3.0...v0.4.0) (2026-12-05)


### Features

* **catalog:** databases, schemas and tables with DDL, USE, SHOW and DESCRIBE ([#43](https://github.com/yusukensanta/snowmock/issues/43)) ([c7994cc](https://github.com/yusukensanta/snowmock/commit/c7994cc1656cf1149b222037e0cd00f8d8401f41))

## [0.3.0](https://github.com/yusukensanta/snowmock/compare/v0.2.0...v0.3.0) (2026-12-05)


### Features

* **service:** sessions and query endpoints; Node driver runs SELECT 1 ([#39](https://github.com/yusukensanta/snowmock/issues/39)) ([ed07396](https://github.com/yusukensanta/snowmock/commit/ed07396e892777e209515669f567d5a3cadcc9f8)), closes [#17](https://github.com/yusukensanta/snowmock/issues/17)

## [0.2.0](https://github.com/yusukensanta/snowmock/compare/v0.1.1...v0.2.0) (2026-12-05)


### Features

* **protocol:** driver wire types and JSON rowset encoding ([#37](https://github.com/yusukensanta/snowmock/issues/37)) ([38dbfbc](https://github.com/yusukensanta/snowmock/commit/38dbfbcda6babdcc6d95757f44a76dd1998eaa3d)), closes [#16](https://github.com/yusukensanta/snowmock/issues/16)

## [0.1.1](https://github.com/yusukensanta/snowmock/compare/v0.1.0...v0.1.1) (2026-12-05)


### Bug Fixes

* **ci:** exclude the generated CHANGELOG from typos ([#35](https://github.com/yusukensanta/snowmock/issues/35)) ([1b9a2a1](https://github.com/yusukensanta/snowmock/commit/1b9a2a115e9cb8d4c5d65ec9c6fc8de156e1358d))
* **docker:** build tool variants on trixie for Python 3.12+ ([#33](https://github.com/yusukensanta/snowmock/issues/33)) ([06ba53c](https://github.com/yusukensanta/snowmock/commit/06ba53cbb5f42971a33ccdcc19f6111531bf7d1b))

## 0.1.0 (2026-12-05)


### Features

* M0 foundations — workspace, server skeleton, Docker, CI/CD ([#28](https://github.com/yusukensanta/snowmock/issues/28)) ([111f96c](https://github.com/yusukensanta/snowmock/commit/111f96c61605db200df156cbf6937fa6b1c07bed))


### Bug Fixes

* **release:** start the first release at 0.1.0 ([#32](https://github.com/yusukensanta/snowmock/issues/32)) ([04b3f49](https://github.com/yusukensanta/snowmock/commit/04b3f495dc66ffce1fb284756d0a3565c51bfd80))

## Changelog

Maintained by release-please from Conventional Commit messages.
