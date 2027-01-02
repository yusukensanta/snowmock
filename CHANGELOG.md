# Changelog

## [0.27.0](https://github.com/yusukensanta/snowmock/compare/v0.26.0...v0.27.0) (2027-01-02)


### Features

* **catalog:** a log of each table's changes ([#1791](https://github.com/yusukensanta/snowmock/issues/1791)) ([5de9908](https://github.com/yusukensanta/snowmock/commit/5de9908db0c23332596b4f54e2ac0da48a3c7f45))
* **catalog:** SHOW TABLES HISTORY ([#1717](https://github.com/yusukensanta/snowmock/issues/1717)) ([c8d57c3](https://github.com/yusukensanta/snowmock/commit/c8d57c31c2bfc03097490d8f049b7029e2707c47))
* **catalog:** the log of a table's changes ends with its period ([#1803](https://github.com/yusukensanta/snowmock/issues/1803)) ([cd10273](https://github.com/yusukensanta/snowmock/commit/cd102731c3d411bb5f685ba3f1cc059ce966b78e))
* **scripts:** record conformance cases in a schema of their own ([#1795](https://github.com/yusukensanta/snowmock/issues/1795)) ([6f6f878](https://github.com/yusukensanta/snowmock/commit/6f6f87881e6dc9f2903ca3a9503f41a3cc8d151b))
* **service:** a schema is cloned as it was ([#1814](https://github.com/yusukensanta/snowmock/issues/1814)) ([561c7ec](https://github.com/yusukensanta/snowmock/commit/561c7ecc532e4e5d5daaf2a7b23da9db7e3f7592))
* **service:** a table is cloned as it was ([#1806](https://github.com/yusukensanta/snowmock/issues/1806)) ([8dd5d50](https://github.com/yusukensanta/snowmock/commit/8dd5d509c6bb23a4b47b3eb1674449454c48acd8))
* **service:** AT and BEFORE are read and checked ([#1786](https://github.com/yusukensanta/snowmock/issues/1786)) ([30005ec](https://github.com/yusukensanta/snowmock/commit/30005ecc3458d0554c4c63831cb42479f728aa3d))
* **service:** every change of a table is in the log ([#1793](https://github.com/yusukensanta/snowmock/issues/1793)) ([f8a5fa0](https://github.com/yusukensanta/snowmock/commit/f8a5fa07339da0a66a180535e26debf68126b75a))
* **service:** queries read an old version of a table ([#1798](https://github.com/yusukensanta/snowmock/issues/1798)) ([706fea4](https://github.com/yusukensanta/snowmock/commit/706fea40965bcd1fc878295bc8a4f262b59b6e5d))
* **sql:** FROM DUAL reads one row, as on Snowflake ([#1794](https://github.com/yusukensanta/snowmock/issues/1794)) ([2c34c3c](https://github.com/yusukensanta/snowmock/commit/2c34c3ca92cfafce7e2a7d93bbe13570ee3e1a00))
* **xtask:** write the pass rate of the conformance cases into coverage.md ([#1781](https://github.com/yusukensanta/snowmock/issues/1781)) ([72f00a0](https://github.com/yusukensanta/snowmock/commit/72f00a02c15d9431ba53481425fe25245d4cac53))


### Bug Fixes

* **exec:** 001038, 001010 and NEGATE say what Snowflake says ([#1804](https://github.com/yusukensanta/snowmock/issues/1804)) ([ad376ad](https://github.com/yusukensanta/snowmock/commit/ad376ada6f9def28ab792653b01eab6e16d52ec6))
* **exec:** a binary value takes a format in TO_VARCHAR ([#1769](https://github.com/yusukensanta/snowmock/issues/1769)) ([09498f3](https://github.com/yusukensanta/snowmock/commit/09498f36a6a14a0ea55baa35a4a228999528644e))
* **exec:** a cast to DECFLOAT that the type refuses has Snowflake's code ([#1820](https://github.com/yusukensanta/snowmock/issues/1820)) ([8ee4ddc](https://github.com/yusukensanta/snowmock/commit/8ee4ddcf64f92f4912b62ccc9e455afb9522b0c1))
* **exec:** a conditional of a boolean and a VARIANT is a BOOLEAN ([#1754](https://github.com/yusukensanta/snowmock/issues/1754)) ([fff253d](https://github.com/yusukensanta/snowmock/commit/fff253da4167a7787d17d8db397162eda07de273))
* **exec:** a date, time or binary value has no cast to another type ([#1740](https://github.com/yusukensanta/snowmock/issues/1740)) ([3366b42](https://github.com/yusukensanta/snowmock/commit/3366b425dbfa7feb62d2071078c84ab5fbf3e7b6))
* **exec:** a FLOAT is a condition of CONDITIONAL_TRUE_EVENT, a date is 001044 ([#1807](https://github.com/yusukensanta/snowmock/issues/1807)) ([487448a](https://github.com/yusukensanta/snowmock/commit/487448af89e5d2cdcddb7ded079288aaf2ac55f4))
* **exec:** a FLOAT's remainder is Snowflake's ([#1726](https://github.com/yusukensanta/snowmock/issues/1726)) ([0c5ec87](https://github.com/yusukensanta/snowmock/commit/0c5ec87a1bc710fef13d2c7f716b6c0b831dc504))
* **exec:** a function of texts reads a boolean, date, time or timestamp ([#1760](https://github.com/yusukensanta/snowmock/issues/1760)) ([1c63e81](https://github.com/yusukensanta/snowmock/commit/1c63e810281cbc01544df4d88530f983f5c9c997))
* **exec:** a hexadecimal number format takes no signed text ([#1752](https://github.com/yusukensanta/snowmock/issues/1752)) ([5cb41d7](https://github.com/yusukensanta/snowmock/commit/5cb41d76e75c730633664f0fcb33a1b8b69838c7))
* **exec:** a key of OBJECT_AGG is its text ([#1741](https://github.com/yusukensanta/snowmock/issues/1741)) ([3cd07fa](https://github.com/yusukensanta/snowmock/commit/3cd07fa78c13c0ead77f9144091aa2b5bc762210))
* **exec:** a NULL element of an array orders below every value ([#1817](https://github.com/yusukensanta/snowmock/issues/1817)) ([9028b7c](https://github.com/yusukensanta/snowmock/commit/9028b7cb4fdf09e602d9f7d2a02d452931b68d35))
* **exec:** a NULL in a variance or KURTOSIS is a whole number ([#1801](https://github.com/yusukensanta/snowmock/issues/1801)) ([e5ee04c](https://github.com/yusukensanta/snowmock/commit/e5ee04c1a9594953e7091265b8a508c0dd452ca1))
* **exec:** a NUMBER as a text argument keeps the zeros of its scale ([#1721](https://github.com/yusukensanta/snowmock/issues/1721)) ([2a55a2f](https://github.com/yusukensanta/snowmock/commit/2a55a2f764ac9b66503a98d87d32ae1a7b1213dd))
* **exec:** a statistic of two columns over a type it doesn't read is 001007 ([#1789](https://github.com/yusukensanta/snowmock/issues/1789)) ([ecd0781](https://github.com/yusukensanta/snowmock/commit/ecd078126a0f00df5e5c31ac126c97204f3b3953))
* **exec:** a sum or variance of a type that is no number is 001044 ([#1783](https://github.com/yusukensanta/snowmock/issues/1783)) ([5156da2](https://github.com/yusukensanta/snowmock/commit/5156da2b43fde30bfc60af06e597b21ce087bdc2))
* **exec:** a VARIANT as a whole number has 18 digits ([#1756](https://github.com/yusukensanta/snowmock/issues/1756)) ([f3f1696](https://github.com/yusukensanta/snowmock/commit/f3f16960f2513bb5c2bb114becf7196a91dc9a36))
* **exec:** a VARIANT on the right of a BOOLEAN, ARRAY or OBJECT is cast to it ([#1746](https://github.com/yusukensanta/snowmock/issues/1746)) ([6380d51](https://github.com/yusukensanta/snowmock/commit/6380d51e19767826d0affc1f12bb4f8fd7b58abf))
* **exec:** a VARIANT read as text has the greatest length ([#1757](https://github.com/yusukensanta/snowmock/issues/1757)) ([809969f](https://github.com/yusukensanta/snowmock/commit/809969f37f4aa94de8935db458cc429e73cbfd45))
* **exec:** an aggregate beside a NULL stays in the query ([#1742](https://github.com/yusukensanta/snowmock/issues/1742)) ([9ad04c8](https://github.com/yusukensanta/snowmock/commit/9ad04c8f732640bd7b4c1447334c1e46d39322ac))
* **exec:** an operator over types it doesn't take is 001044 ([#1773](https://github.com/yusukensanta/snowmock/issues/1773)) ([85cc1a4](https://github.com/yusukensanta/snowmock/commit/85cc1a4728ca4830bbe2e3ae8924633f3335dbc7))
* **exec:** APPROX_COUNT_DISTINCT and APPROX_TOP_K count no written NULL ([#1736](https://github.com/yusukensanta/snowmock/issues/1736)) ([5a4dba5](https://github.com/yusukensanta/snowmock/commit/5a4dba5631bec28048a8c32c87a7473d53c9d280))
* **exec:** arithmetic beside NULL is typed as Snowflake types it ([#1743](https://github.com/yusukensanta/snowmock/issues/1743)) ([5e82867](https://github.com/yusukensanta/snowmock/commit/5e828678784c24d0e9c39953a6f72bafccc7a68f))
* **exec:** array functions read numbers of texts and VARIANTs as Snowflake ([#1747](https://github.com/yusukensanta/snowmock/issues/1747)) ([d73bb80](https://github.com/yusukensanta/snowmock/commit/d73bb8002b234b896d3c5e328fac30053ab5e0a1))
* **exec:** AS_BINARY has the greatest length of bytes ([#1775](https://github.com/yusukensanta/snowmock/issues/1775)) ([b418ec1](https://github.com/yusukensanta/snowmock/commit/b418ec16b599b2c6d2d97dc8655e8047677fcfca))
* **exec:** CHECK_JSON names a stray colon as Snowflake does ([#1763](https://github.com/yusukensanta/snowmock/issues/1763)) ([41c5f35](https://github.com/yusukensanta/snowmock/commit/41c5f357ea1c86b3ce861f22013de3438321b2d1))
* **exec:** COALESCE takes two arguments or more ([#1730](https://github.com/yusukensanta/snowmock/issues/1730)) ([ce347b4](https://github.com/yusukensanta/snowmock/commit/ce347b4af56941690a976d170bc2ee2ba7143e8a))
* **exec:** CORR, COVAR and REGR read a text as a number ([#1758](https://github.com/yusukensanta/snowmock/issues/1758)) ([448059d](https://github.com/yusukensanta/snowmock/commit/448059d04736babf07703a5bf84bde3fcc878e75))
* **exec:** DATE and TIME read other values as Snowflake does ([#1764](https://github.com/yusukensanta/snowmock/issues/1764)) ([74596a6](https://github.com/yusukensanta/snowmock/commit/74596a62ae2019e58936dffb435b195b400e4bff))
* **exec:** DECODE and CASE x WHEN of a column cast a VARIANT as = does ([#1767](https://github.com/yusukensanta/snowmock/issues/1767)) ([5de10ff](https://github.com/yusukensanta/snowmock/commit/5de10ff5f11bd9d3c920296cdc3a9acbad891bc0))
* **exec:** EQUAL_NULL and IS DISTINCT FROM cast a VARIANT as = does ([#1765](https://github.com/yusukensanta/snowmock/issues/1765)) ([e3cfd9b](https://github.com/yusukensanta/snowmock/commit/e3cfd9b3de9b5250c7b08722783b11f179f389cc))
* **exec:** error texts write calls and operators as Snowflake does ([#1782](https://github.com/yusukensanta/snowmock/issues/1782)) ([bc68f95](https://github.com/yusukensanta/snowmock/commit/bc68f954d993ae538b4a2a563c91e158a3ee00c3))
* **exec:** formats with a leading G, and a FLOAT in hexadecimal ([#1759](https://github.com/yusukensanta/snowmock/issues/1759)) ([81c8f45](https://github.com/yusukensanta/snowmock/commit/81c8f45b5049ff357bd594952c9c03479c858c0e))
* **exec:** functions of bits and numbers read a VARIANT as Snowflake ([#1750](https://github.com/yusukensanta/snowmock/issues/1750)) ([3f0e985](https://github.com/yusukensanta/snowmock/commit/3f0e985da46b7bd19c47a519b20c5a5a156c011b))
* **exec:** functions of numbers refuse a type they don't take with 001044 ([#1733](https://github.com/yusukensanta/snowmock/issues/1733)) ([c8da551](https://github.com/yusukensanta/snowmock/commit/c8da551dd9e7768388d73141558a59ab3ae2b6a0))
* **exec:** functions of texts refuse a type they don't take with 001044 ([#1738](https://github.com/yusukensanta/snowmock/issues/1738)) ([fbf0bcc](https://github.com/yusukensanta/snowmock/commit/fbf0bcccf1d4a20ec04c45dbde6bb9cedd950940))
* **exec:** LAG and LEAD of a text beside a NULL default are as long as can be ([#1813](https://github.com/yusukensanta/snowmock/issues/1813)) ([4574cdf](https://github.com/yusukensanta/snowmock/commit/4574cdf5584222b34532b073ca5cfe0485acd05f))
* **exec:** LIKE of a date, and what LIKE, BETWEEN and COLLATE refuse ([#1823](https://github.com/yusukensanta/snowmock/issues/1823)) ([9078d60](https://github.com/yusukensanta/snowmock/commit/9078d60ef8698cb5b234b6d9ddba9a19a278db76))
* **exec:** MEDIAN and PERCENTILE_CONT of what has no middle are 001010 ([#1796](https://github.com/yusukensanta/snowmock/issues/1796)) ([7eab937](https://github.com/yusukensanta/snowmock/commit/7eab937feb02d9ff4b1eafddfeda4e6974efb6a9))
* **exec:** MIN and MAX over a window take no ARRAY or OBJECT ([#1805](https://github.com/yusukensanta/snowmock/issues/1805)) ([e0b9658](https://github.com/yusukensanta/snowmock/commit/e0b96583220c05e4287cf887ef258a2e1a62c22c))
* **exec:** more functions of numbers and texts refuse a wrong type ([#1818](https://github.com/yusukensanta/snowmock/issues/1818)) ([a07cbe3](https://github.com/yusukensanta/snowmock/commit/a07cbe3ce7252b3017050964034e4247ec5bf87e))
* **exec:** REGR_COUNT only asks whether its first argument is there ([#1778](https://github.com/yusukensanta/snowmock/issues/1778)) ([73527ab](https://github.com/yusukensanta/snowmock/commit/73527abab2e7cf6b6dd20d87a034e68b69e8f4ff))
* **exec:** REGR_R2 and REGR_SXY read beside a NULL ([#1797](https://github.com/yusukensanta/snowmock/issues/1797)) ([f424ea8](https://github.com/yusukensanta/snowmock/commit/f424ea8d3316e2810dfc07d87905b05bbb60978a))
* **exec:** ROUND beside a NULL has the type of the call ([#1776](https://github.com/yusukensanta/snowmock/issues/1776)) ([cdfe249](https://github.com/yusukensanta/snowmock/commit/cdfe249c2326e5144dbcddd93e763a912437bb3b))
* **exec:** ROUND takes a rounding mode ([#1768](https://github.com/yusukensanta/snowmock/issues/1768)) ([71ee212](https://github.com/yusukensanta/snowmock/commit/71ee2128dd3286b33a837464eabbd6058db95b4e))
* **exec:** the functions of a FLOAT read strings and refuse other types ([#1753](https://github.com/yusukensanta/snowmock/issues/1753)) ([9bd14ea](https://github.com/yusukensanta/snowmock/commit/9bd14eac0d682994361542a44e90cd3cfeff9254))
* **exec:** the key of GET is an index only as a NUMBER ([#1725](https://github.com/yusukensanta/snowmock/issues/1725)) ([34bb84e](https://github.com/yusukensanta/snowmock/commit/34bb84e4a85986957c5b261613456fe9cae245ff))
* **exec:** the statistics of two columns read a VARIANT as a number ([#1792](https://github.com/yusukensanta/snowmock/issues/1792)) ([b6d3692](https://github.com/yusukensanta/snowmock/commit/b6d36922d73fc8d5e9b14f7ffd1d47ee445c0bc9))
* **exec:** TO_CHAR of a number with a format gives the greatest length ([#1729](https://github.com/yusukensanta/snowmock/issues/1729)) ([06359e2](https://github.com/yusukensanta/snowmock/commit/06359e24342ac542eff3bf0f5447a9da089e5a17))
* **exec:** TO_CHAR writes one digit and an exponent with EEEE ([#1761](https://github.com/yusukensanta/snowmock/issues/1761)) ([54a217a](https://github.com/yusukensanta/snowmock/commit/54a217ae937d9ab856ff3386d8f417818682e7f9))
* **exec:** TRANSLATE, POSITION and PARSE_IP refuse what Snowflake refuses ([#1772](https://github.com/yusukensanta/snowmock/issues/1772)) ([90e37ea](https://github.com/yusukensanta/snowmock/commit/90e37eadc1e9ac8c7faec9378a06a634014438e3))
* **exec:** TRIM and other functions of texts refuse what Snowflake refuses ([#1762](https://github.com/yusukensanta/snowmock/issues/1762)) ([18305d2](https://github.com/yusukensanta/snowmock/commit/18305d20a319817e4ee7c8b0ca5e1cedf75caa8f))
* **exec:** TRY_CAST takes only what Snowflake takes by the value's type ([#1723](https://github.com/yusukensanta/snowmock/issues/1723)) ([bb403b3](https://github.com/yusukensanta/snowmock/commit/bb403b364cbe262bc83d2b31c12c3fbd64ab9de5))
* **exec:** TRY_PARSE_JSON, ARRAY_SIZE and STRIP_NULL_VALUE take numbers and booleans ([#1731](https://github.com/yusukensanta/snowmock/issues/1731)) ([95b3391](https://github.com/yusukensanta/snowmock/commit/95b33918063650e7febe15d1d01c1bb174fab283))
* **exec:** TYPEOF and IS_* refuse strings, dates, times and binary values ([#1720](https://github.com/yusukensanta/snowmock/issues/1720)) ([c5f1955](https://github.com/yusukensanta/snowmock/commit/c5f1955853db385e1d7093fd160c5b5ae6c1702f))
* **exec:** types that don't go together are 001038 or 001010 ([#1784](https://github.com/yusukensanta/snowmock/issues/1784)) ([3a3e4f8](https://github.com/yusukensanta/snowmock/commit/3a3e4f84607d903377d05671e6f8712fdb36e7be))
* **exec:** what TRUNC, MONTHS_BETWEEN and TIMESTAMP_NTZ_FROM_PARTS refuse ([#1766](https://github.com/yusukensanta/snowmock/issues/1766)) ([fc22e99](https://github.com/yusukensanta/snowmock/commit/fc22e99893703aa9699edb7901134262260bae63))
* **exec:** XMLGET of a value that is no XML is NULL ([#1774](https://github.com/yusukensanta/snowmock/issues/1774)) ([bbe03e3](https://github.com/yusukensanta/snowmock/commit/bbe03e38456ced6b931fcfa2595b8f341237c7fd))
* **record:** a key file under ~ is found with connector 5 ([#1809](https://github.com/yusukensanta/snowmock/issues/1809)) ([563cf84](https://github.com/yusukensanta/snowmock/commit/563cf8484cbfc8177e0088def50fbcfb1dcae9f9))
* **service:** a new column takes an id that no older version has ([#1800](https://github.com/yusukensanta/snowmock/issues/1800)) ([dcfedf7](https://github.com/yusukensanta/snowmock/commit/dcfedf7a5edfaea847522a21ebdea2591390cad0))
* **sql:** a function of texts sees the places of a recursive CTE's alias ([#1727](https://github.com/yusukensanta/snowmock/issues/1727)) ([adb23de](https://github.com/yusukensanta/snowmock/commit/adb23de91e27e3f341b66c4b171c3c359bc404fd))
* **sql:** a text of a recursive CTE's alias has the column's places ([#1714](https://github.com/yusukensanta/snowmock/issues/1714)) ([2be1515](https://github.com/yusukensanta/snowmock/commit/2be15152fe663dd7072457f8f512402bb644409d))
* **sql:** a VALUES list takes no conversion by a number format ([#1699](https://github.com/yusukensanta/snowmock/issues/1699)) ([5225106](https://github.com/yusukensanta/snowmock/commit/5225106f1b19b953a611ad2bb149169d3f8ab1ce))
* **sql:** a VALUES list takes no FLOAT or BOOLEAN made a text ([#1719](https://github.com/yusukensanta/snowmock/issues/1719)) ([b8649ee](https://github.com/yusukensanta/snowmock/commit/b8649ee016c3893d178e20bf11a461a82e3394d6))
* **sql:** ARRAY_UNIQUE_AGG takes a written DISTINCT ([#1749](https://github.com/yusukensanta/snowmock/issues/1749)) ([4f4f88e](https://github.com/yusukensanta/snowmock/commit/4f4f88e932ed155eb9940eae5b66514696a143a8))
* **sql:** at and before are aliases of a table ([#1715](https://github.com/yusukensanta/snowmock/issues/1715)) ([f0717a9](https://github.com/yusukensanta/snowmock/commit/f0717a94a18f308527fed82e2d996bb6da04b4f8))
* **sql:** CREATE FUNCTION and PROCEDURE refuse the words Snowflake refuses ([#1732](https://github.com/yusukensanta/snowmock/issues/1732)) ([50f3b46](https://github.com/yusukensanta/snowmock/commit/50f3b463ce03ec99a1eaac31ecf9b5b4450933ec))
* **sql:** CREATE STAGE and FILE FORMAT refuse what Snowflake refuses ([#1739](https://github.com/yusukensanta/snowmock/issues/1739)) ([7c536ee](https://github.com/yusukensanta/snowmock/commit/7c536ee201861a1506d90afd46a8eb82bef5b3db))
* **sql:** CREATE TABLE takes a comma behind a property ([#1755](https://github.com/yusukensanta/snowmock/issues/1755)) ([68f9f37](https://github.com/yusukensanta/snowmock/commit/68f9f374512e38d0c7a69db84fab245d747743b0))
* **sql:** CREATE VIEW refuses the words Snowflake refuses ([#1728](https://github.com/yusukensanta/snowmock/issues/1728)) ([595eb1c](https://github.com/yusukensanta/snowmock/commit/595eb1c3b4a3c23e6457a037088983922dac6be9))
* **sql:** IS TRUE, FALSE and UNKNOWN are a syntax error ([#1734](https://github.com/yusukensanta/snowmock/issues/1734)) ([970da7a](https://github.com/yusukensanta/snowmock/commit/970da7a113bbc6beedaf97ba3679f35eca88a84d))
* **sql:** masking and row access policies refuse words behind the body ([#1744](https://github.com/yusukensanta/snowmock/issues/1744)) ([0a4a865](https://github.com/yusukensanta/snowmock/commit/0a4a86569fd78e1820159d137edefe5df3d0615d))
* **sql:** MEDIAN and VARIANCE take no DISTINCT ([#1745](https://github.com/yusukensanta/snowmock/issues/1745)) ([392a5a0](https://github.com/yusukensanta/snowmock/commit/392a5a09a44eac1cda74f6378cf87435436c4acb))
* **sql:** more functions of a text see the converted alias of a recursive CTE ([#1770](https://github.com/yusukensanta/snowmock/issues/1770)) ([68a9ed7](https://github.com/yusukensanta/snowmock/commit/68a9ed71a8a0c1dccbaec73e4d984fec3bb64ed7))
* **sql:** rules and login policies take no WITH ([#1707](https://github.com/yusukensanta/snowmock/issues/1707)) ([74fb625](https://github.com/yusukensanta/snowmock/commit/74fb6252476192aa5a4180ea0fadd964a052264c))
* **sql:** Snowflake's codes for more options of a stage and a file format ([#1751](https://github.com/yusukensanta/snowmock/issues/1751)) ([ba7e402](https://github.com/yusukensanta/snowmock/commit/ba7e4020f2f6f6edf79f1bd9c48ab0adfab34a5b))
* **sql:** the codes of a CREATE that fails for a property ([#1748](https://github.com/yusukensanta/snowmock/issues/1748)) ([da5fbbc](https://github.com/yusukensanta/snowmock/commit/da5fbbcd5168c0a7545ebee257be5b4f6d9eebcc))
* **sql:** the other policies take no property that they don't have ([#1704](https://github.com/yusukensanta/snowmock/issues/1704)) ([1c6b10b](https://github.com/yusukensanta/snowmock/commit/1c6b10b559551fbfb95608b6f19cbb26c9b775e7))
* **sql:** the words of CREATE and ALTER TABLE that Snowflake takes ([#1724](https://github.com/yusukensanta/snowmock/issues/1724)) ([1be42ae](https://github.com/yusukensanta/snowmock/commit/1be42ae6a31c0c85737a64d524e76c60bb65cd76))


### Changed Answers

* **exec:** % and MOD of a FLOAT give x - trunc(x / y) * y, so 1.0 % 0.1 is 0 where it was 0.09999999999999995 ([#1726](https://github.com/yusukensanta/snowmock/issues/1726)) ([0c5ec87](https://github.com/yusukensanta/snowmock/commit/0c5ec87a1bc710fef13d2c7f716b6c0b831dc504))
* **exec:** `LAG` and `LEAD` of a text with a written `NULL` default are `VARCHAR(134217728)`, as on Snowflake, where they had the value's length; `CREATE TABLE … AS SELECT` makes such columns of them ([#1813](https://github.com/yusukensanta/snowmock/issues/1813)) ([4574cdf](https://github.com/yusukensanta/snowmock/commit/4574cdf5584222b34532b073ca5cfe0485acd05f))
* **exec:** `VARIANCE`, `VAR_SAMP`, `VAR_POP` and `KURTOSIS` of a `NULL` are `NUMBER(38,6)` and `NUMBER(38,12)`, as on Snowflake, where they were `FLOAT`; `CREATE TABLE … AS SELECT` makes such columns of them, which round ([#1801](https://github.com/yusukensanta/snowmock/issues/1801)) ([e5ee04c](https://github.com/yusukensanta/snowmock/commit/e5ee04c1a9594953e7091265b8a508c0dd452ca1))
* **exec:** a `NULL` element of an array orders below every value, as on Snowflake, where it ordered above every value: `<`, `>`, `ORDER BY`, `MIN`, `MAX`, `GREATEST` and `LEAST` of such arrays answer otherwise ([#1817](https://github.com/yusukensanta/snowmock/issues/1817)) ([9028b7c](https://github.com/yusukensanta/snowmock/commit/9028b7cb4fdf09e602d9f7d2a02d452931b68d35))
* **exec:** a BOOLEAN, ARRAY or OBJECT compared with a VARIANT on its right casts the VARIANT, so true = to_variant('yes') and [3] = to_variant(3) are true ([#1746](https://github.com/yusukensanta/snowmock/issues/1746)) ([6380d51](https://github.com/yusukensanta/snowmock/commit/6380d51e19767826d0affc1f12bb4f8fd7b58abf))
* **exec:** a NUMBER plus or minus NULL, NULL % NULL, -NULL, and DIV0 or MOD of a string and NULL give Snowflake's types ([#1743](https://github.com/yusukensanta/snowmock/issues/1743)) ([5e82867](https://github.com/yusukensanta/snowmock/commit/5e828678784c24d0e9c39953a6f72bafccc7a68f))
* **exec:** a NUMBER with a scale keeps its zeros as a text argument of SPLIT, STRTOK, STRTOK_TO_ARRAY and ARRAY_TO_STRING and as a key of OBJECT_INSERT, OBJECT_DELETE, OBJECT_PICK and GET_IGNORE_CASE: a NUMBER(10,2) of 12.5 is '12.50', as on Snowflake, where it was '12.5' ([#1721](https://github.com/yusukensanta/snowmock/issues/1721)) ([2a55a2f](https://github.com/yusukensanta/snowmock/commit/2a55a2f764ac9b66503a98d87d32ae1a7b1213dd))
* **exec:** a VARIANT that holds a boolean or the text of a number is a place, count or bound in ARRAY_REMOVE_AT, ARRAY_INSERT, ARRAY_SLICE, ARRAY_REPEAT, ARRAY_GENERATE_RANGE and STRTOK; the result was NULL ([#1747](https://github.com/yusukensanta/snowmock/issues/1747)) ([d73bb80](https://github.com/yusukensanta/snowmock/commit/d73bb8002b234b896d3c5e328fac30053ab5e0a1))
* **exec:** an operator over types that Snowflake doesn't take fails with 001044 where it failed with SNOWMOCK-0001, which a Snowflake Scripting EXCEPTION handler can now catch ([#1773](https://github.com/yusukensanta/snowmock/issues/1773)) ([85cc1a4](https://github.com/yusukensanta/snowmock/commit/85cc1a4728ca4830bbe2e3ae8924633f3335dbc7))
* **exec:** AS_BINARY is BINARY(67108864), as on Snowflake, where it was BINARY(8388608) ([#1775](https://github.com/yusukensanta/snowmock/issues/1775)) ([b418ec1](https://github.com/yusukensanta/snowmock/commit/b418ec16b599b2c6d2d97dc8655e8047677fcfca))
* **exec:** CHECK_JSON of a text such as a time of day with seconds says "misplaced colon, pos 3", as on Snowflake, where it said "garbage after valid input document" ([#1763](https://github.com/yusukensanta/snowmock/issues/1763)) ([41c5f35](https://github.com/yusukensanta/snowmock/commit/41c5f357ea1c86b3ce861f22013de3438321b2d1))
* **exec:** DECODE and CASE x WHEN cast a VARIANT to the BOOLEAN, ARRAY or OBJECT they compare it with, but for a constant TRUE ([#1767](https://github.com/yusukensanta/snowmock/issues/1767)) ([5de10ff](https://github.com/yusukensanta/snowmock/commit/5de10ff5f11bd9d3c920296cdc3a9acbad891bc0))
* **exec:** EQUAL_NULL and IS [NOT] DISTINCT FROM cast a VARIANT on the right of a BOOLEAN, ARRAY or OBJECT, so EQUAL_NULL(true, to_variant('yes')) is true ([#1765](https://github.com/yusukensanta/snowmock/issues/1765)) ([e3cfd9b](https://github.com/yusukensanta/snowmock/commit/e3cfd9b3de9b5250c7b08722783b11f179f389cc))
* **exec:** GET and value[key] take a FLOAT for the name of an attribute and not for an index, as Snowflake does: ARRAY_CONSTRUCT('a', 'b')[1::FLOAT] is NULL and was 'b'. So is an index that a block computes into a variable without a type, such as LET n := 4/2. Cast it to INT ([#1725](https://github.com/yusukensanta/snowmock/issues/1725)) ([34bb84e](https://github.com/yusukensanta/snowmock/commit/34bb84e4a85986957c5b261613456fe9cae245ff))
* **exec:** GREATEST, LEAST, COALESCE, NVL, NVL2, IFF, CASE and DECODE of a boolean and a VARIANT after it are a BOOLEAN, as on Snowflake; they were a VARIANT ([#1754](https://github.com/yusukensanta/snowmock/issues/1754)) ([fff253d](https://github.com/yusukensanta/snowmock/commit/fff253da4167a7787d17d8db397162eda07de273))
* **exec:** NULLIF of a boolean and a string reads the string as a boolean, so NULLIF(TRUE, 'TRUE') is NULL ([#1754](https://github.com/yusukensanta/snowmock/issues/1754)) ([fff253d](https://github.com/yusukensanta/snowmock/commit/fff253da4167a7787d17d8db397162eda07de273))
* **exec:** NULLIF, GREATEST and LEAST of a string and a boolean, and NULLIF of a string and a value of another type, are VARCHAR(134217728) in the metadata of a result, as on Snowflake ([#1776](https://github.com/yusukensanta/snowmock/issues/1776)) ([cdfe249](https://github.com/yusukensanta/snowmock/commit/cdfe249c2326e5144dbcddd93e763a912437bb3b))
* **exec:** PARSE_URL of a TIME has no fraction of a second in its path, as on Snowflake ([#1760](https://github.com/yusukensanta/snowmock/issues/1760)) ([1c63e81](https://github.com/yusukensanta/snowmock/commit/1c63e810281cbc01544df4d88530f983f5c9c997))
* **exec:** ROUND and TRUNC of a number with the places written as a string, as ROUND(n, '1'), keep the scale of the number, as on Snowflake: 1.50 where it was 1.5 ([#1776](https://github.com/yusukensanta/snowmock/issues/1776)) ([cdfe249](https://github.com/yusukensanta/snowmock/commit/cdfe249c2326e5144dbcddd93e763a912437bb3b))
* **exec:** ROUND of two strings is a FLOAT, as on Snowflake; it was a NUMBER ([#1776](https://github.com/yusukensanta/snowmock/issues/1776)) ([cdfe249](https://github.com/yusukensanta/snowmock/commit/cdfe249c2326e5144dbcddd93e763a912437bb3b))
* **exec:** ROUND, TRUNC, DATEADD, DATEDIFF, DATE_TRUNC and LAST_DAY of an aggregate beside a NULL, as in SELECT ROUND(MAX(n), NULL) FROM t, and ABS(MAX(NULL)) and the like give one row, as on Snowflake; they gave a row for each row of the table ([#1742](https://github.com/yusukensanta/snowmock/issues/1742)) ([9ad04c8](https://github.com/yusukensanta/snowmock/commit/9ad04c8f732640bd7b4c1447334c1e46d39322ac))
* **exec:** SYSTEM$TYPEOF of a text made from a VARIANT, and a result's column length, are VARCHAR(134217728), not 16777216 plus the other text's ([#1757](https://github.com/yusukensanta/snowmock/issues/1757)) ([809969f](https://github.com/yusukensanta/snowmock/commit/809969f37f4aa94de8935db458cc429e73cbfd45))
* **exec:** TO_CHAR and TO_VARCHAR of a number with a format return VARCHAR(134217728), not VARCHAR(16777216), and so do expressions built on them ([#1729](https://github.com/yusukensanta/snowmock/issues/1729)) ([06359e2](https://github.com/yusukensanta/snowmock/commit/06359e24342ac542eff3bf0f5447a9da089e5a17))
* **exec:** TRANSLATE with the same character twice in the second argument takes the last one, as Snowflake, so TRANSLATE('abc', 'bb', 'xy') is ayc (was axc) ([#1772](https://github.com/yusukensanta/snowmock/issues/1772)) ([90e37ea](https://github.com/yusukensanta/snowmock/commit/90e37eadc1e9ac8c7faec9378a06a634014438e3))
* **exec:** types that don't go together in a conditional or beside an ARRAY or OBJECT fail with 001038 or 001010, and unary minus of a BOOLEAN, ARRAY or OBJECT with 001044, which a Snowflake Scripting EXCEPTION handler can now catch ([#1784](https://github.com/yusukensanta/snowmock/issues/1784)) ([3a3e4f8](https://github.com/yusukensanta/snowmock/commit/3a3e4f84607d903377d05671e6f8712fdb36e7be))
* **exec:** WIDTH_BUCKET reads a VARIANT as a FLOAT, as Snowflake, so a number of more than 15 digits in one can be in another bucket ([#1750](https://github.com/yusukensanta/snowmock/issues/1750)) ([3f0e985](https://github.com/yusukensanta/snowmock/commit/3f0e985da46b7bd19c47a519b20c5a5a156c011b))
* **sql:** `APPROX_COUNT_DISTINCT` and `HLL` count no row for a written `NULL` argument, as on Snowflake, so `APPROX_COUNT_DISTINCT(NULL)` is 0 ([#1736](https://github.com/yusukensanta/snowmock/issues/1736)) ([5a4dba5](https://github.com/yusukensanta/snowmock/commit/5a4dba5631bec28048a8c32c87a7473d53c9d280))
* **sql:** `REGR_COUNT` and what is computed from it have Snowflake's 18 digits, so `REGR_COUNT(y, x) + 1` is a `NUMBER(19,0)`, also in the columns of a table or view made from it ([#1758](https://github.com/yusukensanta/snowmock/issues/1758)) ([448059d](https://github.com/yusukensanta/snowmock/commit/448059d04736babf07703a5bf84bde3fcc878e75))
* **sql:** a `NUMBER` key of `OBJECT_AGG` keeps the zeros of its scale, as on Snowflake: 12.5 of a `NUMBER(10,2)` is `"12.50"` ([#1741](https://github.com/yusukensanta/snowmock/issues/1741)) ([3cd07fa](https://github.com/yusukensanta/snowmock/commit/3cd07fa78c13c0ead77f9144091aa2b5bc762210))
* **sql:** an unquoted, unqualified DUAL is Snowflake's table of one NULL row, also where the schema has a table or the statement a WITH query of that name, which were read before; write "DUAL" or the qualified name for them ([#1794](https://github.com/yusukensanta/snowmock/issues/1794)) ([2c34c3c](https://github.com/yusukensanta/snowmock/commit/2c34c3ca92cfafce7e2a7d93bbe13570ee3e1a00))
* **sql:** in a recursive CTE such as `SELECT 7 x, REPEAT(x, 2) … UNION ALL SELECT 1.25, …`, functions of a text such as `REPEAT`, `STRTOK`, `REGEXP_REPLACE`, `BASE64_ENCODE` and the hashes now see `7.00`, as on Snowflake, where they saw `7` ([#1770](https://github.com/yusukensanta/snowmock/issues/1770)) ([68a9ed7](https://github.com/yusukensanta/snowmock/commit/68a9ed71a8a0c1dccbaec73e4d984fec3bb64ed7))
* **sql:** in a recursive CTE, a function that takes a text, `LIKE` and `RLIKE` see an alias of its own `SELECT` with the places of the column's type, so `LPAD(x, 6, '0')` of `7 x` beside a step of `1.25` is `007.00`, as on Snowflake ([#1727](https://github.com/yusukensanta/snowmock/issues/1727)) ([adb23de](https://github.com/yusukensanta/snowmock/commit/adb23de91e27e3f341b66c4b171c3c359bc404fd))
* **sql:** in a recursive CTE, a text made of an alias of its own `SELECT` has the places of the column's type, so `x::VARCHAR` of `7 x` beside a step of `1.25` is `7.00`, as on Snowflake, also where the text is filtered or compared ([#1714](https://github.com/yusukensanta/snowmock/issues/1714)) ([2be1515](https://github.com/yusukensanta/snowmock/commit/2be15152fe663dd7072457f8f512402bb644409d))


### Statements Refused Now

* **exec:** `MIN` and `MAX` over a window of an `ARRAY` or `OBJECT` fail (002016), as on Snowflake and as the plain aggregates do ([#1805](https://github.com/yusukensanta/snowmock/issues/1805)) ([e0b9658](https://github.com/yusukensanta/snowmock/commit/e0b96583220c05e4287cf887ef258a2e1a62c22c))
* **exec:** `REGR_COUNT(DISTINCT x, x)` of a number column, which counted the distinct values, fails (001014): Snowflake takes no `DISTINCT` there ([#1778](https://github.com/yusukensanta/snowmock/issues/1778)) ([73527ab](https://github.com/yusukensanta/snowmock/commit/73527abab2e7cf6b6dd20d87a034e68b69e8f4ff))
* **exec:** a CAST of an integer constant or a typed NULL to DATE, TIME or BINARY (for example 1704067200::DATE or NULL::INT::DATE), which gave a value before, fails with 001007. Read a number of seconds as a timestamp first, or cast a string ([#1740](https://github.com/yusukensanta/snowmock/issues/1740)) ([3366b42](https://github.com/yusukensanta/snowmock/commit/3366b425dbfa7feb62d2071078c84ab5fbf3e7b6))
* **exec:** a place past 32 bits in ARRAY_REMOVE_AT, ARRAY_INSERT, ARRAY_SLICE and STRTOK fails with 100039, and a FLOAT or a number in a VARIANT of ten digits or more, or a NaN, with 100046 ([#1747](https://github.com/yusukensanta/snowmock/issues/1747)) ([d73bb80](https://github.com/yusukensanta/snowmock/commit/d73bb8002b234b896d3c5e328fac30053ab5e0a1))
* **exec:** a recursive CTE whose anchor is one of these of a `NULL` and whose next term is a `FLOAT` fails (`SNOWMOCK-0001`), as Snowflake refuses it ([#1801](https://github.com/yusukensanta/snowmock/issues/1801)) ([e5ee04c](https://github.com/yusukensanta/snowmock/commit/e5ee04c1a9594953e7091265b8a508c0dd452ca1))
* **exec:** a VARIANT or FLOAT of more than 18 digits before the point in the functions of bits, such as BITAND(1000000000000000000::VARIANT, 6) (100046) ([#1756](https://github.com/yusukensanta/snowmock/issues/1756)) ([f3f1696](https://github.com/yusukensanta/snowmock/commit/f3f16960f2513bb5c2bb114becf7196a91dc9a36))
* **exec:** ABS, CHR, ASCII, LOWER, UPPER, INITCAP, LENGTH, OCTET_LENGTH, BIT_LENGTH and REVERSE of a type that Snowflake doesn't take fail with 001044 also where a NULL beside them in ADD_MONTHS, DATEADD or DATE_TRUNC left them unread ([#1818](https://github.com/yusukensanta/snowmock/issues/1818)) ([a07cbe3](https://github.com/yusukensanta/snowmock/commit/a07cbe3ce7252b3017050964034e4247ec5bf87e))
* **exec:** ADD_MONTHS with a date as the months (ADD_MONTHS(d, d)) and CHARINDEX or POSITION with a boolean, a date or a time as the start (CHARINDEX('b', 'abcb', TRUE)) fail with 001044, as on Snowflake ([#1738](https://github.com/yusukensanta/snowmock/issues/1738)) ([fbf0bcc](https://github.com/yusukensanta/snowmock/commit/fbf0bcccf1d4a20ec04c45dbde6bb9cedd950940))
* **exec:** an aggregate of texts that are no numbers beside a NULL in arithmetic and the functions of numbers and bits, such as MAX(s) + NULL (100038) ([#1756](https://github.com/yusukensanta/snowmock/issues/1756)) ([f3f1696](https://github.com/yusukensanta/snowmock/commit/f3f16960f2513bb5c2bb114becf7196a91dc9a36))
* **exec:** ARRAY_TO_STRING of an array that holds a JSON null fails with 100071 (it was written as an empty text), and so does a VARIANT that holds no number as a place, count or bound of an array function (the result was NULL) ([#1747](https://github.com/yusukensanta/snowmock/issues/1747)) ([d73bb80](https://github.com/yusukensanta/snowmock/commit/d73bb8002b234b896d3c5e328fac30053ab5e0a1))
* **exec:** BOOLAND, BOOLOR and BOOLXOR with an argument that is no number, also where the other one decides the result (100038, and 100071 for a VARIANT) ([#1754](https://github.com/yusukensanta/snowmock/issues/1754)) ([fff253d](https://github.com/yusukensanta/snowmock/commit/fff253da4167a7787d17d8db397162eda07de273))
* **exec:** CEIL, FLOOR and ROUND of a boolean, a date, a binary value, an array or an object fail with 001044 also where a NULL beside them in ADD_MONTHS, DATEADD or DATE_TRUNC left them unread, as ADD_MONTHS(NULL, CEIL(TRUE)) ([#1733](https://github.com/yusukensanta/snowmock/issues/1733)) ([c8da551](https://github.com/yusukensanta/snowmock/commit/c8da551dd9e7768388d73141558a59ab3ae2b6a0))
* **exec:** COALESCE with one argument (000938). Write the argument alone. A view or a column default that has one fails where it is read or used ([#1730](https://github.com/yusukensanta/snowmock/issues/1730)) ([ce347b4](https://github.com/yusukensanta/snowmock/commit/ce347b4af56941690a976d170bc2ee2ba7143e8a))
* **exec:** DATE of an array or an object fails with 001044 also where a NULL beside it in ADD_MONTHS, DATEADD or DATE_TRUNC left it unread, as ADD_MONTHS(NULL, DATE(ARRAY_CONSTRUCT(1))) ([#1764](https://github.com/yusukensanta/snowmock/issues/1764)) ([74596a6](https://github.com/yusukensanta/snowmock/commit/74596a62ae2019e58936dffb435b195b400e4bff))
* **exec:** DEFAULT -NULL on a VARCHAR, BOOLEAN or VARIANT column fails, as on Snowflake, and -NULL beside a string in a UNION or VALUES list reads the string as a number (100038) ([#1743](https://github.com/yusukensanta/snowmock/issues/1743)) ([5e82867](https://github.com/yusukensanta/snowmock/commit/5e828678784c24d0e9c39953a6f72bafccc7a68f))
* **exec:** GREATEST, LEAST, COALESCE, NVL, NVL2, IFF, CASE and DECODE of a boolean and a VARIANT after it, where that holds no boolean (100071) ([#1754](https://github.com/yusukensanta/snowmock/issues/1754)) ([fff253d](https://github.com/yusukensanta/snowmock/commit/fff253da4167a7787d17d8db397162eda07de273))
* **exec:** PARSE_IP with a third argument that is no constant, as a column (001015) ([#1772](https://github.com/yusukensanta/snowmock/issues/1772)) ([90e37ea](https://github.com/yusukensanta/snowmock/commit/90e37eadc1e9ac8c7faec9378a06a634014438e3))
* **exec:** RLIKE and REGEXP_LIKE of an array, an object or a binary beside a NULL in ADD_MONTHS (ADD_MONTHS(NULL, a RLIKE 'x')) fail with 001044, as on Snowflake ([#1738](https://github.com/yusukensanta/snowmock/issues/1738)) ([fbf0bcc](https://github.com/yusukensanta/snowmock/commit/fbf0bcccf1d4a20ec04c45dbde6bb9cedd950940))
* **exec:** ROUND with a written NULL is a number, so beside a string that is no number it fails (100038), in COALESCE, NVL, IFF, CASE, GREATEST, UNION and comparisons, and beside a date (001038, 001790 in a UNION), as does an INSERT of it into a column of dates (002023) ([#1776](https://github.com/yusukensanta/snowmock/issues/1776)) ([cdfe249](https://github.com/yusukensanta/snowmock/commit/cdfe249c2326e5144dbcddd93e763a912437bb3b))
* **exec:** ROUND with more than three arguments and TRUNC with more than two, also where one of them is a NULL, as TRUNC(NULL, 1, 'x') (000939) ([#1768](https://github.com/yusukensanta/snowmock/issues/1768)) ([71ee212](https://github.com/yusukensanta/snowmock/commit/71ee2128dd3286b33a837464eabbd6058db95b4e))
* **exec:** such a comparison fails with 100071 where the VARIANT can't be cast, as on Snowflake, also in IN, NULLIF and JOIN USING ([#1746](https://github.com/yusukensanta/snowmock/issues/1746)) ([6380d51](https://github.com/yusukensanta/snowmock/commit/6380d51e19767826d0affc1f12bb4f8fd7b58abf))
* **exec:** these fail with 001044, as on Snowflake: REPEAT with a boolean, date, time or timestamp as the count (REPEAT('a', TRUE)), DATE_FROM_PARTS and TIME_FROM_PARTS with a date or a time as a part (DATE_FROM_PARTS(2024, d, 1)), and ROUND of a boolean, a date, a timestamp or an array to NULL places (ROUND(TRUE, NULL)); ROUND(12.5, NULL) is still NULL ([#1733](https://github.com/yusukensanta/snowmock/issues/1733)) ([c8da551](https://github.com/yusukensanta/snowmock/commit/c8da551dd9e7768388d73141558a59ab3ae2b6a0))
* **exec:** they fail with 100071 where the VARIANT can't be cast, as on Snowflake ([#1765](https://github.com/yusukensanta/snowmock/issues/1765)) ([e3cfd9b](https://github.com/yusukensanta/snowmock/commit/e3cfd9b3de9b5250c7b08722783b11f179f389cc))
* **exec:** they fail with 100071 where the VARIANT can't be cast, as on Snowflake, also in PIVOT with IN (FALSE) over a VARIANT column ([#1767](https://github.com/yusukensanta/snowmock/issues/1767)) ([5de10ff](https://github.com/yusukensanta/snowmock/commit/5de10ff5f11bd9d3c920296cdc3a9acbad891bc0))
* **exec:** TIME of a TIME value (001010). Write the value alone ([#1764](https://github.com/yusukensanta/snowmock/issues/1764)) ([74596a6](https://github.com/yusukensanta/snowmock/commit/74596a62ae2019e58936dffb435b195b400e4bff))
* **exec:** TO_BINARY of a NULL without a type and a format (000939), and TRY_TO_BINARY of such a NULL (001065); write NULL::VARCHAR ([#1769](https://github.com/yusukensanta/snowmock/issues/1769)) ([09498f3](https://github.com/yusukensanta/snowmock/commit/09498f36a6a14a0ea55baa35a4a228999528644e))
* **exec:** TRANSLATE with a third argument that is longer than the second (100078); the rest was ignored ([#1772](https://github.com/yusukensanta/snowmock/issues/1772)) ([90e37ea](https://github.com/yusukensanta/snowmock/commit/90e37eadc1e9ac8c7faec9378a06a634014438e3))
* **exec:** TRIM with three arguments (000939), HEX_ENCODE with a second argument that is no number, as HEX_ENCODE('ab', TRUE), and BASE64_ENCODE with a binary value as its third one (001044) ([#1762](https://github.com/yusukensanta/snowmock/issues/1762)) ([18305d2](https://github.com/yusukensanta/snowmock/commit/18305d20a319817e4ee7c8b0ca5e1cedf75caa8f))
* **exec:** TRIM, LTRIM and RTRIM of a binary value, an array or an object fail with 001044 also where a NULL beside them in ADD_MONTHS, DATEADD or DATE_TRUNC left them unread, as DATE_TRUNC(NULL, TRIM(ARRAY_CONSTRUCT(1))) ([#1762](https://github.com/yusukensanta/snowmock/issues/1762)) ([18305d2](https://github.com/yusukensanta/snowmock/commit/18305d20a319817e4ee7c8b0ca5e1cedf75caa8f))
* **exec:** TRUNC of a string with a second argument that is no number (002150, 002151 or 002016) ([#1766](https://github.com/yusukensanta/snowmock/issues/1766)) ([fc22e99](https://github.com/yusukensanta/snowmock/commit/fc22e99893703aa9699edb7901134262260bae63))
* **exec:** TRUNC of a VARIANT with a second argument (002150, 002151 or 002016); cast the value first, as in TRUNC(v::NUMBER(10,2), 1) ([#1766](https://github.com/yusukensanta/snowmock/issues/1766)) ([fc22e99](https://github.com/yusukensanta/snowmock/commit/fc22e99893703aa9699edb7901134262260bae63))
* **exec:** TRY_CAST of a number, boolean or binary value to another type, also to a NUMBER of another precision or scale, fails with 001065, or 001007 where CAST can't convert it either. Use CAST, or TRY_CAST of the value as a string ([#1723](https://github.com/yusukensanta/snowmock/issues/1723)) ([bb403b3](https://github.com/yusukensanta/snowmock/commit/bb403b364cbe262bc83d2b31c12c3fbd64ab9de5))
* **exec:** TYPEOF and the IS_… functions of a string, date, time, timestamp or binary value (001044). Cast it to VARIANT first. A bound NULL of type ANY is a string here, so TYPEOF(?) of it fails too ([#1720](https://github.com/yusukensanta/snowmock/issues/1720)) ([c5f1955](https://github.com/yusukensanta/snowmock/commit/c5f1955853db385e1d7093fd160c5b5ae6c1702f))
* **service:** CREATE VIEW whose query has an AT or a BEFORE fails as on Snowflake when a table is missing (002003) or a column is unknown (000904); the view was made, and could not be read ([#1786](https://github.com/yusukensanta/snowmock/issues/1786)) ([30005ec](https://github.com/yusukensanta/snowmock/commit/30005ecc3458d0554c4c63831cb42479f728aa3d))
* **sql:** `MEDIAN(DISTINCT x)` fails with `001014` and `VARIANCE(DISTINCT x)` with `000002`, as on Snowflake, also in a view made before; `VAR_SAMP` takes `DISTINCT` ([#1745](https://github.com/yusukensanta/snowmock/issues/1745)) ([392a5a0](https://github.com/yusukensanta/snowmock/commit/392a5a09a44eac1cda74f6378cf87435436c4acb))
* **sql:** a CREATE FUNCTION or PROCEDURE with words before AS that Snowflake doesn't take: a word that means nothing or a clause or comma out of place (001003), a property it doesn't have (001420), a table's parameter (001009), a bad value such as COMMENT = 1 (001008), an unknown language (002072), EXECUTE AS of a function (090243) ([#1732](https://github.com/yusukensanta/snowmock/issues/1732)) ([50f3b46](https://github.com/yusukensanta/snowmock/commit/50f3b463ce03ec99a1eaac31ecf9b5b4450933ec))
* **sql:** a CREATE of a policy with a comma or a word of another statement behind the body, such as COPY GRANTS or STRICT (001003), and for a masking or row access policy a property written twice (001424) or a number as its comment (001008) ([#1744](https://github.com/yusukensanta/snowmock/issues/1744)) ([0a4a865](https://github.com/yusukensanta/snowmock/commit/0a4a86569fd78e1820159d137edefe5df3d0615d))
* **sql:** a CREATE STAGE or FILE FORMAT with a format option given two values (002308), an option of JSON, Parquet or XML on a CSV format (002135), an unknown copy option (002307), PARSE_HEADER with SKIP_HEADER (002350), an unknown BINARY_FORMAT (002104), or a directory flag that is no boolean (001008), and a CREATE TABLE with ENABLE_DATA_COMPACTION twice (001424) ([#1751](https://github.com/yusukensanta/snowmock/issues/1751)) ([ba7e402](https://github.com/yusukensanta/snowmock/commit/ba7e4020f2f6f6edf79f1bd9c48ab0adfab34a5b))
* **sql:** a CREATE STAGE or FILE FORMAT with something Snowflake doesn't take: a word that means nothing or a misplaced comma (001003), a property it doesn't have (001420), a bad value such as TYPE = NOPE (001008), an unknown option (001006), a CSV option for another file type (002135), a file format with a comment and nothing else (002029), also as GET_DDL writes it for a CSV format with default options ([#1739](https://github.com/yusukensanta/snowmock/issues/1739)) ([7c536ee](https://github.com/yusukensanta/snowmock/commit/7c536ee201861a1506d90afd46a8eb82bef5b3db))
* **sql:** a CREATE TABLE with a comment without = or with empty brackets (001003), or with COMMENT or DATA_RETENTION_TIME_IN_DAYS twice (001424); CREATE SEQUENCE with WITH and nothing behind it (001003); a tag or a stream with a table's parameter (001009) or a bad value for one (001008), and a tag with a number as its comment (001008) ([#1748](https://github.com/yusukensanta/snowmock/issues/1748)) ([da5fbbc](https://github.com/yusukensanta/snowmock/commit/da5fbbcd5168c0a7545ebee257be5b4f6d9eebcc))
* **sql:** a CREATE TABLE with a second list in brackets behind its columns (001003) ([#1755](https://github.com/yusukensanta/snowmock/issues/1755)) ([68f9f37](https://github.com/yusukensanta/snowmock/commit/68f9f374512e38d0c7a69db84fab245d747743b0))
* **sql:** a CREATE VIEW with words before AS that Snowflake doesn't take: a word that means nothing or a misplaced comma (001003), a property written twice (001424), one that a view doesn't have (001420), an option of a table such as FILE_FORMAT (001004), a bad value such as COMMENT = 5 (001008) ([#1728](https://github.com/yusukensanta/snowmock/issues/1728)) ([595eb1c](https://github.com/yusukensanta/snowmock/commit/595eb1c3b4a3c23e6457a037088983922dac6be9))
* **sql:** CREATE of a network rule, password, session or authentication policy with WITH, also WITH TAG (001003) ([#1707](https://github.com/yusukensanta/snowmock/issues/1707)) ([74fb625](https://github.com/yusukensanta/snowmock/commit/74fb6252476192aa5a4180ea0fadd964a052264c))
* **sql:** CREATE of an aggregation, projection, join, privacy or storage lifecycle policy with a property that it doesn't have (001420), with a number or a boolean as the comment (001008) or with text behind TAG (001003) ([#1704](https://github.com/yusukensanta/snowmock/issues/1704)) ([1c6b10b](https://github.com/yusukensanta/snowmock/commit/1c6b10b559551fbfb95608b6f19cbb26c9b775e7))
* **sql:** in a `VALUES` list, `TO_CHAR` of a written number with a format (other than `TM9` over a `NUMBER`) and `TO_NUMBER`, `TO_DECIMAL`, `TO_NUMERIC`, `TO_DOUBLE` and their `TRY_` forms of a written text with one fail with `002014`, as on Snowflake; `INSERT … SELECT` takes them ([#1699](https://github.com/yusukensanta/snowmock/issues/1699)) ([5225106](https://github.com/yusukensanta/snowmock/commit/5225106f1b19b953a611ad2bb149169d3f8ab1ce))
* **sql:** in a `VALUES` list, a written `FLOAT` or `BOOLEAN` made a text by a cast, `TO_CHAR`, `||` or `CONCAT` fails with `002014`, as on Snowflake; `INSERT … SELECT` takes it ([#1719](https://github.com/yusukensanta/snowmock/issues/1719)) ([b8649ee](https://github.com/yusukensanta/snowmock/commit/b8649ee016c3893d178e20bf11a461a82e3394d6))
* **sql:** in a recursive CTE, a cast of such an alias to a string too short for the longer text, such as `x::CHAR(3)` of `7 x` beside a step of `1.25`, fails with `100078`, as on Snowflake ([#1714](https://github.com/yusukensanta/snowmock/issues/1714)) ([2be1515](https://github.com/yusukensanta/snowmock/commit/2be15152fe663dd7072457f8f512402bb644409d))
* **sql:** IS [NOT] TRUE, FALSE and UNKNOWN fail with 001003, as on Snowflake, also when a stored procedure, task or pipe that has one runs. Views made with one are still read ([#1734](https://github.com/yusukensanta/snowmock/issues/1734)) ([970da7a](https://github.com/yusukensanta/snowmock/commit/970da7a113bbc6beedaf97ba3679f35eca88a84d))

## [0.26.0](https://github.com/yusukensanta/snowmock/compare/v0.25.0...v0.26.0) (2027-01-01)


### Features

* **service:** SHOW STREAMS and DESCRIBE STREAM have Snowflake's columns ([#1649](https://github.com/yusukensanta/snowmock/issues/1649)) ([e87e41a](https://github.com/yusukensanta/snowmock/commit/e87e41ae64a14ae37d30619ccdf0087c3ba4e035))


### Bug Fixes

* **exec:** a conditional of a widened bit function has 38 digits ([#1674](https://github.com/yusukensanta/snowmock/issues/1674)) ([6cab775](https://github.com/yusukensanta/snowmock/commit/6cab775c9a73b62d8f5ebf278093f21e243e5420))
* **exec:** a literal of a year after 9999 is a timestamp ([#1670](https://github.com/yusukensanta/snowmock/issues/1670)) ([8b23c60](https://github.com/yusukensanta/snowmock/commit/8b23c60debcfa4bf33d73bcd743d0d3a94155a93))
* **exec:** a panic in an engine task keeps its text from the client ([#1692](https://github.com/yusukensanta/snowmock/issues/1692)) ([6819933](https://github.com/yusukensanta/snowmock/commit/6819933fe940c4b34533c8d50f08cb213acff092)), closes [#1673](https://github.com/yusukensanta/snowmock/issues/1673)
* **exec:** a recursion over a retyped anchor no longer panics ([#1676](https://github.com/yusukensanta/snowmock/issues/1676)) ([2b08a86](https://github.com/yusukensanta/snowmock/commit/2b08a863442db82f7ae256086b0111274fa55101))
* **exec:** a recursion over a wildcard anchor takes a step that computes a number ([#1681](https://github.com/yusukensanta/snowmock/issues/1681)) ([d4317aa](https://github.com/yusukensanta/snowmock/commit/d4317aa1504ce1fff93d29078bb0f53308a9c545))
* **exec:** ABS and ROUND of a widened bit function have 38 digits ([#1695](https://github.com/yusukensanta/snowmock/issues/1695)) ([6b96b12](https://github.com/yusukensanta/snowmock/commit/6b96b12c12773d98ee55591416fe958033f40445))
* **exec:** OBJECT_AGG takes no text as its value ([#1657](https://github.com/yusukensanta/snowmock/issues/1657)) ([8bdbe79](https://github.com/yusukensanta/snowmock/commit/8bdbe79bdfbfe49eccb99852d86d339e42abf30d))
* **exec:** the AS_ functions make a VARIANT of a number or a boolean ([#1659](https://github.com/yusukensanta/snowmock/issues/1659)) ([d47ac92](https://github.com/yusukensanta/snowmock/commit/d47ac92e59e43dc0281a4e44c094f43092125ec8))
* **exec:** the ranking functions count with 18 digits ([#1650](https://github.com/yusukensanta/snowmock/issues/1650)) ([89d405e](https://github.com/yusukensanta/snowmock/commit/89d405ec4992d6b7ebd7e84696b7ccc2122341ac))
* **exec:** TO_CHAR writes TME, and INF and NAN in the format's case ([#1677](https://github.com/yusukensanta/snowmock/issues/1677)) ([9d1f582](https://github.com/yusukensanta/snowmock/commit/9d1f582634785abebfade2d2e521885bfb290faa))
* **exec:** what is computed from GROUPING has its 18 digits ([#1697](https://github.com/yusukensanta/snowmock/issues/1697)) ([6ea062b](https://github.com/yusukensanta/snowmock/commit/6ea062b5da8f4b838b9fd33903eab86ba77ce440))
* **service:** a rename doesn't commit the open transaction ([#1662](https://github.com/yusukensanta/snowmock/issues/1662)) ([db20a6c](https://github.com/yusukensanta/snowmock/commit/db20a6cc064866095f579864eace1c61b6e88e05))
* **service:** CREATE VIEW and CREATE FUNCTION refuse OBJECT_AGG of a text ([#1665](https://github.com/yusukensanta/snowmock/issues/1665)) ([1e96042](https://github.com/yusukensanta/snowmock/commit/1e96042f40824c7d59712d1c33670161dcf8727e))
* **service:** EXECUTE IMMEDIATE refuses an empty statement before another one ([#1645](https://github.com/yusukensanta/snowmock/issues/1645)) ([06d08c0](https://github.com/yusukensanta/snowmock/commit/06d08c07b35024333555ca194e44f3af2a0b84b3))
* **service:** SHOW STREAMS ... LIMIT FROM starts at the name it gives ([#1653](https://github.com/yusukensanta/snowmock/issues/1653)) ([60f88ae](https://github.com/yusukensanta/snowmock/commit/60f88ae001a72f656820d0b55f49fd79b000ff1f))
* **sql:** * after a joined side leaves its repeated columns out ([#1686](https://github.com/yusukensanta/snowmock/issues/1686)) ([1054309](https://github.com/yusukensanta/snowmock/commit/1054309f8a39e24bc6d8691ddff7204e11eac430))
* **sql:** $n counts the columns of a CTE over a USING join ([#1679](https://github.com/yusukensanta/snowmock/issues/1679)) ([7dae8cc](https://github.com/yusukensanta/snowmock/commit/7dae8cc2460ccff8045ca06c0d62ce533743a37a))
* **sql:** a number with a plus sign keeps a recursive CTE's column narrow ([#1651](https://github.com/yusukensanta/snowmock/issues/1651)) ([a5e000e](https://github.com/yusukensanta/snowmock/commit/a5e000eb9b4fd7164b8cc1b2cea6235000af4e79))
* **sql:** a pipe is made of one COPY, and its values are checked ([#1690](https://github.com/yusukensanta/snowmock/issues/1690)) ([681a0ef](https://github.com/yusukensanta/snowmock/commit/681a0ef9e894bcfcdd888411854f6deaf726f555))
* **sql:** a property behind WITH is not lost ([#1675](https://github.com/yusukensanta/snowmock/issues/1675)) ([2d79925](https://github.com/yusukensanta/snowmock/commit/2d79925cdebc88fbac41a52588df94518a23c7d8))
* **sql:** ALTER STREAM only sets and unsets, so no stream is renamed ([#1658](https://github.com/yusukensanta/snowmock/issues/1658)) ([9315d8f](https://github.com/yusukensanta/snowmock/commit/9315d8f36ae305f77f7c06f6d40d47d37797edb7))
* **sql:** ALTER STREAM SET and UNSET take a stream's comment only ([#1680](https://github.com/yusukensanta/snowmock/issues/1680)) ([b1addf9](https://github.com/yusukensanta/snowmock/commit/b1addf9f9aaea287935df6a1ee8d95631d619d2a))
* **sql:** CONNECT_BY_ROOT of a star with options is refused, and ORDER SIBLINGS BY in a view ([#1655](https://github.com/yusukensanta/snowmock/issues/1655)) ([3e83bee](https://github.com/yusukensanta/snowmock/commit/3e83beebe5ee27b68db2041f0b4c18cc46f38102))
* **sql:** CREATE ALERT takes no words that mean nothing ([#1683](https://github.com/yusukensanta/snowmock/issues/1683)) ([d4ab24d](https://github.com/yusukensanta/snowmock/commit/d4ab24d3afacdeccfa6bd54f68273d699aa06fe5))
* **sql:** CREATE DYNAMIC TABLE takes no words that mean nothing ([#1689](https://github.com/yusukensanta/snowmock/issues/1689)) ([42bab25](https://github.com/yusukensanta/snowmock/commit/42bab256f3e8ffabb60f05a7e3e3561f0fb90826))
* **sql:** CREATE MATERIALIZED VIEW takes no words that mean nothing ([#1687](https://github.com/yusukensanta/snowmock/issues/1687)) ([0df6f87](https://github.com/yusukensanta/snowmock/commit/0df6f87718d30706253c0efb11da1d565b7a18fb))
* **sql:** CREATE PIPE takes no words that mean nothing ([#1666](https://github.com/yusukensanta/snowmock/issues/1666)) ([c178cca](https://github.com/yusukensanta/snowmock/commit/c178cca65d67fff769c42aa19c680999a55ce9e3))
* **sql:** CREATE TASK takes no words that mean nothing ([#1682](https://github.com/yusukensanta/snowmock/issues/1682)) ([3aa0419](https://github.com/yusukensanta/snowmock/commit/3aa0419de3ff80cc81a1a1805865dd90f6b92b87))
* **sql:** END and ABORT are refused, as on Snowflake ([#1647](https://github.com/yusukensanta/snowmock/issues/1647)) ([76a5941](https://github.com/yusukensanta/snowmock/commit/76a594119f0b28c60557d238a90fc35d359ede0f))
* **sql:** GROUP BY positions and too many grouping sets get Snowflake's codes ([#1648](https://github.com/yusukensanta/snowmock/issues/1648)) ([619521f](https://github.com/yusukensanta/snowmock/commit/619521fa78c7ee0715da0c4160f662d63b522172))
* **sql:** LIKE ALL and a difference of dates are no cells of a VALUES list ([#1656](https://github.com/yusukensanta/snowmock/issues/1656)) ([1797838](https://github.com/yusukensanta/snowmock/commit/179783865e276656d30208fda161132bbc231a65))
* **sql:** no pipe unloads ([#1698](https://github.com/yusukensanta/snowmock/issues/1698)) ([9f69f90](https://github.com/yusukensanta/snowmock/commit/9f69f90cd558f24d69afe6aebf3461d569e0177c))
* **sql:** no pipe, secret or network rule is renamed ([#1668](https://github.com/yusukensanta/snowmock/issues/1668)) ([aef432e](https://github.com/yusukensanta/snowmock/commit/aef432eaf86739b3190882ffc7ae0f9cd91f2389))
* **sql:** no task and no alert takes COPY GRANTS ([#1693](https://github.com/yusukensanta/snowmock/issues/1693)) ([26a5d38](https://github.com/yusukensanta/snowmock/commit/26a5d387a8328403451dc65ea7b33c54906cf0de))
* **sql:** read what stands behind the properties of the other policies ([#1696](https://github.com/yusukensanta/snowmock/issues/1696)) ([656a3a6](https://github.com/yusukensanta/snowmock/commit/656a3a671bb672dfe7f9f1544ce63258eb89fd79))
* **sql:** words behind the body of the other policies are refused ([#1684](https://github.com/yusukensanta/snowmock/issues/1684)) ([08ce99c](https://github.com/yusukensanta/snowmock/commit/08ce99ca70784e95b9b48815ee60ef0f6d961d22))
* **sql:** words that mean nothing behind a policy's body are refused ([#1663](https://github.com/yusukensanta/snowmock/issues/1663)) ([a8bed2c](https://github.com/yusukensanta/snowmock/commit/a8bed2c299a2c2b899f8d3fee6243ee29ae1bd31))


### Changed Answers

* **exec:** arithmetic and aggregates over ROW_NUMBER, RANK, DENSE_RANK and NTILE have Snowflake's narrower NUMBER types, also the columns of a table made from them ([#1650](https://github.com/yusukensanta/snowmock/issues/1650)) ([89d405e](https://github.com/yusukensanta/snowmock/commit/89d405ec4992d6b7ebd7e84696b7ccc2122341ac))
* **exec:** CASE, IFF, DECODE, COALESCE, NVL, NVL2, NULLIF and ZEROIFNULL that return a BITAND, BITOR, BITXOR, BITNOT or shift of a cast to INT, and arithmetic over them, are NUMBER(38,s) and no longer NUMBER(18,s) or NUMBER(20,s) ([#1674](https://github.com/yusukensanta/snowmock/issues/1674)) ([6cab775](https://github.com/yusukensanta/snowmock/commit/6cab775c9a73b62d8f5ebf278093f21e243e5420))
* **exec:** TO_CHAR of an infinite or NaN FLOAT with TM9 or TM in small letters writes it in the same case: 'tm9' gives inf and nan, and 'Tm9' Inf and NaN, no longer INF and NAN ([#1677](https://github.com/yusukensanta/snowmock/issues/1677)) ([9d1f582](https://github.com/yusukensanta/snowmock/commit/9d1f582634785abebfade2d2e521885bfb290faa))
* **exec:** TRY_TO_TIMESTAMP, its _NTZ, _LTZ and _TZ forms and TRY_CAST of a literal with a year after 9999, such as '10000-01-01', give the timestamp and no longer NULL. The Python connector can't hold such a year and fails to fetch it, as it does from Snowflake ([#1670](https://github.com/yusukensanta/snowmock/issues/1670)) ([8b23c60](https://github.com/yusukensanta/snowmock/commit/8b23c60debcfa4bf33d73bcd743d0d3a94155a93))
* **service:** `ALTER … RENAME TO` of a table, view or other object in a schema no longer commits the open transaction, so a `ROLLBACK` behind it takes back what was written, as on Snowflake ([#1662](https://github.com/yusukensanta/snowmock/issues/1662)) ([db20a6c](https://github.com/yusukensanta/snowmock/commit/db20a6cc064866095f579864eace1c61b6e88e05))
* **service:** SHOW STREAMS has Snowflake's 15 columns, and DESCRIBE STREAM answers with the same ones and no longer with a list of properties; the statement of a stream is what GET_DDL gives. table_name and base_tables are NULL for a stream on a stage, or with AT, BEFORE or INSERT_ONLY, that an earlier version made with a name of fewer than three parts: create it again ([#1649](https://github.com/yusukensanta/snowmock/issues/1649)) ([e87e41a](https://github.com/yusukensanta/snowmock/commit/e87e41ae64a14ae37d30619ccdf0087c3ba4e035))
* **service:** SHOW STREAMS with LIMIT n FROM 'name' includes the stream of that name, which it left out. A tool that reads pages by the last name gets that stream again ([#1653](https://github.com/yusukensanta/snowmock/issues/1653)) ([60f88ae](https://github.com/yusukensanta/snowmock/commit/60f88ae001a72f656820d0b55f49fd79b000ff1f))
* **service:** SHOW TERSE STREAMS has the six columns created_on, name, kind, database_name, schema_name and tableOn ([#1649](https://github.com/yusukensanta/snowmock/issues/1649)) ([e87e41a](https://github.com/yusukensanta/snowmock/commit/e87e41ae64a14ae37d30619ccdf0087c3ba4e035))
* **sql:** `*` in a `USING` or `NATURAL` join that follows another join shows each name of that side once, as Snowflake does, so it can have fewer columns, and an unqualified repeated name there means the first one ([#1686](https://github.com/yusukensanta/snowmock/issues/1686)) ([1054309](https://github.com/yusukensanta/snowmock/commit/1054309f8a39e24bc6d8691ddff7204e11eac430))
* **sql:** `ABS`, `ROUND`, `TRUNC`, `FLOOR` and `CEIL` of a bit function of a cast to `INT` give a `NUMBER` of 38 digits, as Snowflake does, also in the columns of a table or view made from them ([#1695](https://github.com/yusukensanta/snowmock/issues/1695)) ([6b96b12](https://github.com/yusukensanta/snowmock/commit/6b96b12c12773d98ee55591416fe958033f40445))
* **sql:** a property behind WITH in CREATE PIPE, TAG, EVENT TABLE or MATERIALIZED VIEW is kept. Make an object again that an older version made so ([#1675](https://github.com/yusukensanta/snowmock/issues/1675)) ([2d79925](https://github.com/yusukensanta/snowmock/commit/2d79925cdebc88fbac41a52588df94518a23c7d8))
* **sql:** a recursive CTE's column written as numbers with a plus sign has their narrow NUMBER type, not 38 digits, also in a table made from it ([#1651](https://github.com/yusukensanta/snowmock/issues/1651)) ([a5e000e](https://github.com/yusukensanta/snowmock/commit/a5e000eb9b4fd7164b8cc1b2cea6235000af4e79))
* **sql:** ALTER STREAM SET COMMENT = NULL gives no comment, and a comment of several parts such as abc.def keeps its case ([#1680](https://github.com/yusukensanta/snowmock/issues/1680)) ([b1addf9](https://github.com/yusukensanta/snowmock/commit/b1addf9f9aaea287935df6a1ee8d95631d619d2a))
* **sql:** DESCRIBE and GET_DDL of a masking or row access policy made with WITH in front of a property no longer end the body with "with" ([#1675](https://github.com/yusukensanta/snowmock/issues/1675)) ([2d79925](https://github.com/yusukensanta/snowmock/commit/2d79925cdebc88fbac41a52588df94518a23c7d8))
* **sql:** what is computed from `GROUPING` or `GROUPING_ID` has Snowflake's digits, so `GROUPING(a) + 1` is a `NUMBER(19,0)`, also in the columns of a table or view made from it ([#1697](https://github.com/yusukensanta/snowmock/issues/1697)) ([6ea062b](https://github.com/yusukensanta/snowmock/commit/6ea062b5da8f4b838b9fd33903eab86ba77ce440))


### Statements Refused Now

* **exec:** `OBJECT_AGG` with a text as its value (001044), as on Snowflake: write `OBJECT_AGG(k, s::VARIANT)`. A view, function, task or dynamic table that has such a call fails the same way when it runs ([#1657](https://github.com/yusukensanta/snowmock/issues/1657)) ([8bdbe79](https://github.com/yusukensanta/snowmock/commit/8bdbe79bdfbfe49eccb99852d86d339e42abf30d))
* **exec:** a value that no longer fits such a narrower column, such as a write of 38 digits into a table made from `ROW_NUMBER() OVER (...) + 1` (100046) ([#1650](https://github.com/yusukensanta/snowmock/issues/1650)) ([89d405e](https://github.com/yusukensanta/snowmock/commit/89d405ec4992d6b7ebd7e84696b7ccc2122341ac))
* **service:** `CREATE VIEW` and `CREATE FUNCTION` with `OBJECT_AGG` of a text as its value (001044), as on Snowflake: write `OBJECT_AGG(k, s::VARIANT)` ([#1665](https://github.com/yusukensanta/snowmock/issues/1665)) ([1e96042](https://github.com/yusukensanta/snowmock/commit/1e96042f40824c7d59712d1c33670161dcf8727e))
* **service:** EXECUTE IMMEDIATE of a text with an empty statement before another one, such as `'; select 1'` or `'select 1 ->> ; select 2'`, fails with 001003, as on Snowflake. Remove the extra `;` ([#1645](https://github.com/yusukensanta/snowmock/issues/1645)) ([06d08c0](https://github.com/yusukensanta/snowmock/commit/06d08c07b35024333555ca194e44f3af2a0b84b3))
* **sql:** `ALTER PIPE` and `ALTER SECRET … RENAME TO` are `001003`, and `ALTER NETWORK RULE … RENAME TO` is `000002`, as on Snowflake ([#1668](https://github.com/yusukensanta/snowmock/issues/1668)) ([aef432e](https://github.com/yusukensanta/snowmock/commit/aef432eaf86739b3190882ffc7ae0f9cd91f2389))
* **sql:** `ALTER STREAM … RENAME TO`, and `ALTER STREAM` with any action but `SET` and `UNSET`, is `001003`, as on Snowflake ([#1658](https://github.com/yusukensanta/snowmock/issues/1658)) ([9315d8f](https://github.com/yusukensanta/snowmock/commit/9315d8f36ae305f77f7c06f6d40d47d37797edb7))
* **sql:** `CONNECT_BY_ROOT (*)` (002139), `CONNECT_BY_ROOT * EXCLUDE` (000904) and `CONNECT_BY_ROOT * ILIKE`, `REPLACE`, `RENAME` or `t.*` with one of them (001003), as on Snowflake. A view stored with one of them is no longer readable (002037): create it again without `CONNECT_BY_ROOT` ([#1655](https://github.com/yusukensanta/snowmock/issues/1655)) ([3e83bee](https://github.com/yusukensanta/snowmock/commit/3e83beebe5ee27b68db2041f0b4c18cc46f38102))
* **sql:** `CREATE MASKING POLICY`, `CREATE ROW ACCESS POLICY` and `ALTER … SET BODY` with words that mean nothing behind the body are `001003`, as on Snowflake ([#1663](https://github.com/yusukensanta/snowmock/issues/1663)) ([a8bed2c](https://github.com/yusukensanta/snowmock/commit/a8bed2c299a2c2b899f8d3fee6243ee29ae1bd31))
* **sql:** `CREATE PIPE` with a bare word before `AS`, such as `COPY GRANTS`, is `001003`, and with a property that a pipe doesn't have `001420`, as on Snowflake ([#1666](https://github.com/yusukensanta/snowmock/issues/1666)) ([c178cca](https://github.com/yusukensanta/snowmock/commit/c178cca65d67fff769c42aa19c680999a55ce9e3))
* **sql:** `CREATE VIEW` over a query with `ORDER SIBLINGS BY` (001003), as on Snowflake; such a view could not be read ([#1655](https://github.com/yusukensanta/snowmock/issues/1655)) ([3e83bee](https://github.com/yusukensanta/snowmock/commit/3e83beebe5ee27b68db2041f0b4c18cc46f38102))
* **sql:** `LIKE ALL` and the difference of two dates, such as `CURRENT_DATE - '2026-01-01'::DATE`, in a `VALUES` list (002014), as on Snowflake. Use `INSERT … SELECT` instead. A view over such a list, and the keyword `DEFAULT` for a column whose default subtracts dates, fail the same way ([#1656](https://github.com/yusukensanta/snowmock/issues/1656)) ([1797838](https://github.com/yusukensanta/snowmock/commit/179783865e276656d30208fda161132bbc231a65))
* **sql:** a statement that counts on the columns `*` no longer shows fails, such as `INSERT … SELECT *` into a table with that many columns (`002020`) or a `UNION ALL` with that many values (`000013`) ([#1686](https://github.com/yusukensanta/snowmock/issues/1686)) ([1054309](https://github.com/yusukensanta/snowmock/commit/1054309f8a39e24bc6d8691ddff7204e11eac430))
* **sql:** a write that no longer fits such a narrower column of a table made from the CTE (100046) ([#1651](https://github.com/yusukensanta/snowmock/issues/1651)) ([a5e000e](https://github.com/yusukensanta/snowmock/commit/a5e000eb9b4fd7164b8cc1b2cea6235000af4e79))
* **sql:** ALTER STREAM SET COMMENT with a number or a boolean (001008) ([#1680](https://github.com/yusukensanta/snowmock/issues/1680)) ([b1addf9](https://github.com/yusukensanta/snowmock/commit/b1addf9f9aaea287935df6a1ee8d95631d619d2a))
* **sql:** ALTER STREAM SET or UNSET of another property than COMMENT, such as APPEND_ONLY (001420), of a property written twice (001424), and SET or UNSET without a property or with a comma at the end (001003) ([#1680](https://github.com/yusukensanta/snowmock/issues/1680)) ([b1addf9](https://github.com/yusukensanta/snowmock/commit/b1addf9f9aaea287935df6a1ee8d95631d619d2a))
* **sql:** CREATE ALERT with words that mean nothing before IF (001003), also a WITH behind a property, with an unknown property such as ERROR_INTEGRATION (001420) or with a property written twice (001424) ([#1683](https://github.com/yusukensanta/snowmock/issues/1683)) ([d4ab24d](https://github.com/yusukensanta/snowmock/commit/d4ab24d3afacdeccfa6bd54f68273d699aa06fe5))
* **sql:** CREATE DYNAMIC TABLE with words that mean nothing before AS (001003), with an unknown property such as CHANGE_TRACKING (001420) or with a property written twice (001424) ([#1689](https://github.com/yusukensanta/snowmock/issues/1689)) ([42bab25](https://github.com/yusukensanta/snowmock/commit/42bab256f3e8ffabb60f05a7e3e3561f0fb90826))
* **sql:** CREATE MATERIALIZED VIEW with words that mean nothing before AS (001003), with an unknown property such as CHANGE_TRACKING (001420) or with a property written twice (001424) ([#1687](https://github.com/yusukensanta/snowmock/issues/1687)) ([0df6f87](https://github.com/yusukensanta/snowmock/commit/0df6f87718d30706253c0efb11da1d565b7a18fb))
* **sql:** CREATE of an aggregation, projection, join, privacy or storage lifecycle policy with a word behind a property, a bare WITH or a comma at the end (001003), or with a property written twice (001424) ([#1696](https://github.com/yusukensanta/snowmock/issues/1696)) ([656a3a6](https://github.com/yusukensanta/snowmock/commit/656a3a671bb672dfe7f9f1544ce63258eb89fd79))
* **sql:** CREATE of an aggregation, projection, join, privacy or storage lifecycle policy with words behind its body (001003) ([#1684](https://github.com/yusukensanta/snowmock/issues/1684)) ([08ce99c](https://github.com/yusukensanta/snowmock/commit/08ce99ca70784e95b9b48815ee60ef0f6d961d22))
* **sql:** CREATE PIPE of a COPY INTO a stage or a URL (002076) ([#1698](https://github.com/yusukensanta/snowmock/issues/1698)) ([9f69f90](https://github.com/yusukensanta/snowmock/commit/9f69f90cd558f24d69afe6aebf3461d569e0177c))
* **sql:** CREATE PIPE with a value that a property doesn't take, such as AUTO_INGEST = 'true' (001008) ([#1690](https://github.com/yusukensanta/snowmock/issues/1690)) ([681a0ef](https://github.com/yusukensanta/snowmock/commit/681a0ef9e894bcfcdd888411854f6deaf726f555))
* **sql:** CREATE PIPE without AS, with another statement than COPY behind it or with words behind the COPY (001003). The GET_DDL text of such a pipe, made by an older version, is refused too ([#1690](https://github.com/yusukensanta/snowmock/issues/1690)) ([681a0ef](https://github.com/yusukensanta/snowmock/commit/681a0ef9e894bcfcdd888411854f6deaf726f555))
* **sql:** CREATE TAG … WITH MULTI_VALUE = FALSE, as without WITH (391930) ([#1675](https://github.com/yusukensanta/snowmock/issues/1675)) ([2d79925](https://github.com/yusukensanta/snowmock/commit/2d79925cdebc88fbac41a52588df94518a23c7d8))
* **sql:** CREATE TASK and CREATE ALERT with COPY GRANTS (001003) ([#1693](https://github.com/yusukensanta/snowmock/issues/1693)) ([26a5d38](https://github.com/yusukensanta/snowmock/commit/26a5d387a8328403451dc65ea7b33c54906cf0de))
* **sql:** CREATE TASK with words that mean nothing before AS (001003), also a WITH behind a property, with an unknown property (001420) or with a property written twice (001424) ([#1682](https://github.com/yusukensanta/snowmock/issues/1682)) ([3aa0419](https://github.com/yusukensanta/snowmock/commit/3aa0419de3ff80cc81a1a1805865dd90f6b92b87))
* **sql:** CREATE VIEW of a query whose GROUP BY is refused (000979, 001104, 000980), also one with a position that snowmock can't read, such as `GROUP BY 2.0` (001104), as on Snowflake ([#1648](https://github.com/yusukensanta/snowmock/issues/1648)) ([619521f](https://github.com/yusukensanta/snowmock/commit/619521fa78c7ee0715da0c4160f662d63b522172))
* **sql:** more than 128 grouping sets in one SELECT, from all its ROLLUP, CUBE and GROUPING SETS multiplied together (000980), as on Snowflake ([#1648](https://github.com/yusukensanta/snowmock/issues/1648)) ([619521f](https://github.com/yusukensanta/snowmock/commit/619521fa78c7ee0715da0c4160f662d63b522172))
* **sql:** the statements `END` and `ABORT`, which ran as COMMIT and ROLLBACK, fail with 001003. Write COMMIT or ROLLBACK ([#1647](https://github.com/yusukensanta/snowmock/issues/1647)) ([76a5941](https://github.com/yusukensanta/snowmock/commit/76a594119f0b28c60557d238a90fc35d359ede0f))

## [0.25.0](https://github.com/yusukensanta/snowmock/compare/v0.24.0...v0.25.0) (2027-01-01)


### Features

* **catalog:** tables for a log of the rows added to a table with a stream ([#1606](https://github.com/yusukensanta/snowmock/issues/1606)) ([056c1c5](https://github.com/yusukensanta/snowmock/commit/056c1c5baf829362cf859b5197564271b436e1c1))
* **catalog:** the store can move the offset of a stream and put it back ([#1632](https://github.com/yusukensanta/snowmock/issues/1632)) ([16b05a9](https://github.com/yusukensanta/snowmock/commit/16b05a955d12f559cba24ab683c8308cc72f215a))
* **exec:** a UUID beside text in a conditional ([#1595](https://github.com/yusukensanta/snowmock/issues/1595)) ([331c44d](https://github.com/yusukensanta/snowmock/commit/331c44d9d48dfc525ae9be9218e4cf40dc43825f))
* **exec:** aggregates and ranking functions take a UUID ([#1597](https://github.com/yusukensanta/snowmock/issues/1597)) ([36b9c00](https://github.com/yusukensanta/snowmock/commit/36b9c00809cdfddf39a69847b349a296b1a6267c))
* **exec:** text functions, || and LIKE take a UUID as its text ([#1591](https://github.com/yusukensanta/snowmock/issues/1591)) ([0482a52](https://github.com/yusukensanta/snowmock/commit/0482a52efafebb88e5b44349d16fdefb14787ad8))
* **service:** a query reads an append-only stream ([#1622](https://github.com/yusukensanta/snowmock/issues/1622)) ([1e03a7c](https://github.com/yusukensanta/snowmock/commit/1e03a7c21c68c224a3c72b2ae13cc50af7ee8a95))
* **service:** an append-only stream is consumed in a transaction ([#1638](https://github.com/yusukensanta/snowmock/issues/1638)) ([2a98f59](https://github.com/yusukensanta/snowmock/commit/2a98f59e385bd2712c526be825ade0398ab00a15))
* **service:** every statement that writes consumes an append-only stream ([#1642](https://github.com/yusukensanta/snowmock/issues/1642)) ([867ce78](https://github.com/yusukensanta/snowmock/commit/867ce78be8ccf62b5c0219d3137387ddbb849aa5))
* **service:** INSERT ... SELECT and CREATE TABLE AS consume an append-only stream ([#1634](https://github.com/yusukensanta/snowmock/issues/1634)) ([b319eb1](https://github.com/yusukensanta/snowmock/commit/b319eb1ddfa48ddd55a6ea9411e25012797ea4b5))
* **service:** log the rows that are added to a table with a stream ([#1612](https://github.com/yusukensanta/snowmock/issues/1612)) ([b40bb5e](https://github.com/yusukensanta/snowmock/commit/b40bb5e9bba950c5f6e33d426ec33daf18bd3fc4))
* **service:** SYSTEM$STREAM_HAS_DATA tells whether a stream has rows ([#1624](https://github.com/yusukensanta/snowmock/issues/1624)) ([98b268e](https://github.com/yusukensanta/snowmock/commit/98b268e1f2179ddc90a4c996443416616ee33852))
* **sql:** a whole number alone is the NUMBER of its digits ([#1589](https://github.com/yusukensanta/snowmock/issues/1589)) ([06f803f](https://github.com/yusukensanta/snowmock/commit/06f803f06ec230c395f66494676c1043c39b6ebb))
* **sql:** CONNECT_BY_ROOT without CONNECT BY is the column itself ([#1604](https://github.com/yusukensanta/snowmock/issues/1604)) ([e838da7](https://github.com/yusukensanta/snowmock/commit/e838da7f8e726c026886169aa92d6a429fdc8ba3))
* **sql:** numbers written in a recursive CTE type its column ([#1593](https://github.com/yusukensanta/snowmock/issues/1593)) ([65247d8](https://github.com/yusukensanta/snowmock/commit/65247d8ea3445762eda52b4632dece657c586742))
* **sql:** OBJECT_CONSTRUCT(*) and HASH(*) beside CONNECT BY ([#1607](https://github.com/yusukensanta/snowmock/issues/1607)) ([82d1e6c](https://github.com/yusukensanta/snowmock/commit/82d1e6c10a5b7cbbac699635b4c9aa62875a3cc7))


### Bug Fixes

* **catalog:** ALTER STAGE SET DIRECTORY keeps the properties it does not name ([#1580](https://github.com/yusukensanta/snowmock/issues/1580)) ([6c18618](https://github.com/yusukensanta/snowmock/commit/6c18618ab2683f5e279afbe84258e60c76d9b7d4))
* **exec:** a function refuses its arguments under IS NULL too ([#1636](https://github.com/yusukensanta/snowmock/issues/1636)) ([35a2f79](https://github.com/yusukensanta/snowmock/commit/35a2f79fbd3646ec5e4ef77d04adf23b9e249206))
* **exec:** a predicate is no default of LAG or LEAD, as on Snowflake ([#1615](https://github.com/yusukensanta/snowmock/issues/1615)) ([ba902db](https://github.com/yusukensanta/snowmock/commit/ba902db340005be6c48cc4a7ac09c4fd76ba718f))
* **exec:** arithmetic over a widened bit function has its 38 digits ([#1601](https://github.com/yusukensanta/snowmock/issues/1601)) ([0fa2b3b](https://github.com/yusukensanta/snowmock/commit/0fa2b3bd94966701983d184daa6dec8c0f81eaa8))
* **exec:** AS_INTEGER and AS_TIMESTAMP_* read a VARIANT alone ([#1639](https://github.com/yusukensanta/snowmock/issues/1639)) ([8f04b6e](https://github.com/yusukensanta/snowmock/commit/8f04b6eb136da5e76705a9a72675f3bb30047c52))
* **exec:** COPY reads no number or time from Parquet bytes ([#1588](https://github.com/yusukensanta/snowmock/issues/1588)) ([141f2f0](https://github.com/yusukensanta/snowmock/commit/141f2f05925e9c9068a99dc2914680ebb5fd1331))
* **exec:** LENGTH and its like count with their digits in arithmetic ([#1640](https://github.com/yusukensanta/snowmock/issues/1640)) ([12e6943](https://github.com/yusukensanta/snowmock/commit/12e6943a37002f8637e3ff2b3feb727849d1a1fb))
* **exec:** NULLIF of a NUMBER and a FLOAT keeps the NUMBER ([#1584](https://github.com/yusukensanta/snowmock/issues/1584)) ([1f8a4fb](https://github.com/yusukensanta/snowmock/commit/1f8a4fbd563d3a3295c8db8d3b65181d7f0885d3))
* **exec:** NULLIF of two numbers has the type that holds both ([#1579](https://github.com/yusukensanta/snowmock/issues/1579)) ([645145b](https://github.com/yusukensanta/snowmock/commit/645145bdfd0d25beeced3ef7437c502a4c2245a8))
* **service:** a block that ends in its transaction undoes a temporary table too ([#1633](https://github.com/yusukensanta/snowmock/issues/1633)) ([10361ab](https://github.com/yusukensanta/snowmock/commit/10361abfa66b58b92653cb704bf0721cd0a72bc3))
* **service:** a rollback undoes all or leaves the transaction open ([#1619](https://github.com/yusukensanta/snowmock/issues/1619)) ([05dd55e](https://github.com/yusukensanta/snowmock/commit/05dd55e58b4f2372d64b9a1799ef29ad5f0125cb))
* **service:** ADD COLUMN ... DEFAULT beside INSERTs no longer stops the server ([#1637](https://github.com/yusukensanta/snowmock/issues/1637)) ([6cb4116](https://github.com/yusukensanta/snowmock/commit/6cb4116f39a37e35d6782b0a232bd4ed28238acf)), closes [#1629](https://github.com/yusukensanta/snowmock/issues/1629)
* **service:** CREATE VIEW checks a query of a stream ([#1628](https://github.com/yusukensanta/snowmock/issues/1628)) ([6ee50da](https://github.com/yusukensanta/snowmock/commit/6ee50da91ce66416fb9f9a7dd90627e6c15f5420))
* **service:** the vectorized scanner reads Parquet bytes as bytes into typed columns ([#1592](https://github.com/yusukensanta/snowmock/issues/1592)) ([bef1ded](https://github.com/yusukensanta/snowmock/commit/bef1ded54e12368d1e18aafb5455dffa1d887918))
* **sql:** a call with wrong arguments is not refused as part of a VALUES list ([#1609](https://github.com/yusukensanta/snowmock/issues/1609)) ([83092a8](https://github.com/yusukensanta/snowmock/commit/83092a89ceb8df6aa0ce197b905cb97ffe774900))
* **sql:** a query of a stream says that snowmock cannot read it ([#1576](https://github.com/yusukensanta/snowmock/issues/1576)) ([53444d6](https://github.com/yusukensanta/snowmock/commit/53444d6f1a9a312e573f6df2d4b6a1e785ade811))
* **sql:** a quoted "$n" that several sources can give is ambiguous ([#1577](https://github.com/yusukensanta/snowmock/issues/1577)) ([892c916](https://github.com/yusukensanta/snowmock/commit/892c9169daa0c519e70e0deaab9aff11352a603f))
* **sql:** a VALUES list refuses more of the calls that Snowflake refuses ([#1603](https://github.com/yusukensanta/snowmock/issues/1603)) ([b218419](https://github.com/yusukensanta/snowmock/commit/b218419df74ebfdc17836f5c8038c5612510eb31))
* **sql:** a VALUES list refuses the calls recorded as refused ([#1598](https://github.com/yusukensanta/snowmock/issues/1598)) ([89eb12c](https://github.com/yusukensanta/snowmock/commit/89eb12c4bae03911a81a5f076a205d6f8907280a))
* **sql:** a VALUES list runs what Snowflake folds away ([#1605](https://github.com/yusukensanta/snowmock/issues/1605)) ([d4f0431](https://github.com/yusukensanta/snowmock/commit/d4f0431686fd8acb76f2d7dedcc7a585d0297b89))
* **sql:** a VALUES list takes no call that gives new values ([#1582](https://github.com/yusukensanta/snowmock/issues/1582)) ([ce98611](https://github.com/yusukensanta/snowmock/commit/ce98611788c2510a90d6f05b87dedb04b5b31f4f))
* **sql:** a VALUES list with what does not compile fails for that ([#1611](https://github.com/yusukensanta/snowmock/issues/1611)) ([a4fe05b](https://github.com/yusukensanta/snowmock/commit/a4fe05be11582df71937e2e22b1ab5be559bb0cf))
* **sql:** a wildcard beside a repeated name reads a VALUES in a FROM ([#1590](https://github.com/yusukensanta/snowmock/issues/1590)) ([785ad05](https://github.com/yusukensanta/snowmock/commit/785ad05e911bf8c1b69fcaccf102f8020f69bc09))
* **sql:** a wildcard beside a repeated name reads LATERAL sources and GENERATOR ([#1583](https://github.com/yusukensanta/snowmock/issues/1583)) ([498bfa7](https://github.com/yusukensanta/snowmock/commit/498bfa77586df649322ae791f2e49c774799e221))
* **sql:** CREATE EVENT TABLE takes no words that mean nothing ([#1625](https://github.com/yusukensanta/snowmock/issues/1625)) ([289a4c6](https://github.com/yusukensanta/snowmock/commit/289a4c657e1818365ce22dd6bb52b8d291abab3f))
* **sql:** CREATE STREAM needs a source that exists ([#1573](https://github.com/yusukensanta/snowmock/issues/1573)) ([03be63c](https://github.com/yusukensanta/snowmock/commit/03be63ca1bf840f0c6e125a828ff58414c92c7bd))
* **sql:** CREATE TAG takes no words that mean nothing ([#1623](https://github.com/yusukensanta/snowmock/issues/1623)) ([91ce070](https://github.com/yusukensanta/snowmock/commit/91ce070ea8a8697e7f3cb21abe337fde1f5bced0))
* **sql:** each written UUID_STRING or RANDOM call has its own values ([#1578](https://github.com/yusukensanta/snowmock/issues/1578)) ([7ae5602](https://github.com/yusukensanta/snowmock/commit/7ae5602738eb80701e3f1d14e262894f6d9d8587))
* **sql:** hierarchy forms that Snowflake refuses are refused ([#1626](https://github.com/yusukensanta/snowmock/issues/1626)) ([92f0e04](https://github.com/yusukensanta/snowmock/commit/92f0e04a85e2e4b83a9a7d5266358eef6c43bfbc))
* **sql:** more functions of values run in a CONNECT BY condition ([#1627](https://github.com/yusukensanta/snowmock/issues/1627)) ([54ea57e](https://github.com/yusukensanta/snowmock/commit/54ea57e495b90baa75ac66f11e9c6fa074a37abc))
* **sql:** ORDER BY after CONNECT BY reads the columns that its conditions read ([#1621](https://github.com/yusukensanta/snowmock/issues/1621)) ([0f32d0f](https://github.com/yusukensanta/snowmock/commit/0f32d0fbed1984ca09c9a0db188e1c3e22e022b6))
* **sql:** the time and the user run in a CONNECT BY condition ([#1631](https://github.com/yusukensanta/snowmock/issues/1631)) ([a01c010](https://github.com/yusukensanta/snowmock/commit/a01c0104b0583347c2eab166bd4031cb09b7320e))
* **sql:** TO_CHAR of a written NULL takes no format ([#1602](https://github.com/yusukensanta/snowmock/issues/1602)) ([257b305](https://github.com/yusukensanta/snowmock/commit/257b305e0eb58b8dd445e648157d2db098a1989a))
* **sql:** words that mean nothing are refused behind policies, contacts, repositories and more ALTER actions ([#1616](https://github.com/yusukensanta/snowmock/issues/1616)) ([0676317](https://github.com/yusukensanta/snowmock/commit/0676317607d5b88514e05dd3e963033a31a138d4))


### Not Readable By Older Versions

* **catalog:** opening a data directory adds three tables and two triggers to its metadata file, which stay empty and unused for now. v0.24.0 opens such a directory and reads and writes it as before ([#1606](https://github.com/yusukensanta/snowmock/issues/1606)) ([056c1c5](https://github.com/yusukensanta/snowmock/commit/056c1c5baf829362cf859b5197564271b436e1c1))
* **service:** an append-only stream on a table keeps its place from now on, for reading it in a later version. When v0.24.0 opens the data directory and writes to that table, changes its columns or alters the stream, that place is lost and the stream has to be created again. Tables are not affected ([#1612](https://github.com/yusukensanta/snowmock/issues/1612)) ([b40bb5e](https://github.com/yusukensanta/snowmock/commit/b40bb5e9bba950c5f6e33d426ec33daf18bd3fc4))


### Changed Answers

* **catalog:** ALTER STAGE … SET DIRECTORY keeps the properties of the directory table that it does not name, so SHOW STAGES, DESCRIBE STAGE and INFORMATION_SCHEMA.STAGES keep showing it enabled. DIRECTORY_ENABLED is FALSE where ENABLE is not TRUE, also with AUTO_REFRESH = TRUE ([#1580](https://github.com/yusukensanta/snowmock/issues/1580)) ([6c18618](https://github.com/yusukensanta/snowmock/commit/6c18618ab2683f5e279afbe84258e60c76d9b7d4))
* **exec:** arithmetic over a bit function of a cast to INT, or of what is made of one, is NUMBER(38,s) as on Snowflake, where it had fewer digits; a table or view made from it gets that type ([#1601](https://github.com/yusukensanta/snowmock/issues/1601)) ([0fa2b3b](https://github.com/yusukensanta/snowmock/commit/0fa2b3bd94966701983d184daa6dec8c0f81eaa8))
* **exec:** NULLIF of a NUMBER and a FLOAT returns the NUMBER with its type and all its digits, as on Snowflake, where it returned a FLOAT. Results built from it, such as sums, products and divisions, follow the rules of a NUMBER ([#1584](https://github.com/yusukensanta/snowmock/issues/1584)) ([1f8a4fb](https://github.com/yusukensanta/snowmock/commit/1f8a4fbd563d3a3295c8db8d3b65181d7f0885d3))
* **exec:** NULLIF of two numbers has a narrower type in DESCRIBE, SYSTEM$TYPEOF and the result's metadata, as on Snowflake: NULLIF(n, 0) over a NUMBER(5,0) is NUMBER(5,0), where 0.24.0 had NUMBER(20,0), and NULLIF(7, 0) is NUMBER(1,0), where it had NUMBER(38,0). The values are the same ([#1579](https://github.com/yusukensanta/snowmock/issues/1579)) ([645145b](https://github.com/yusukensanta/snowmock/commit/645145bdfd0d25beeced3ef7437c502a4c2245a8))
* **exec:** what is computed from `LENGTH`, `OCTET_LENGTH`, `BIT_LENGTH`, `REGEXP_COUNT`, `CHARINDEX`, `POSITION` or `ASCII` has Snowflake's narrower `NUMBER` type (`LENGTH(s) + 1` is `NUMBER(19,0)`), and `NULLIF` of one with a `FLOAT` is a `NUMBER`, not a `FLOAT` ([#1640](https://github.com/yusukensanta/snowmock/issues/1640)) ([12e6943](https://github.com/yusukensanta/snowmock/commit/12e6943a37002f8637e3ff2b3feb727849d1a1fb))
* **exec:** with ON_ERROR = CONTINUE or SKIP_FILE, such rows are now errors and aren't loaded ([#1588](https://github.com/yusukensanta/snowmock/issues/1588)) ([141f2f0](https://github.com/yusukensanta/snowmock/commit/141f2f05925e9c9068a99dc2914680ebb5fd1331))
* **service:** a CREATE TABLE ... AS that fails with 002026 or 002025, because its list of columns has another length than the query or two columns have one name, leaves the open transaction open, as on Snowflake. It committed it, so a ROLLBACK after it undid nothing ([#1638](https://github.com/yusukensanta/snowmock/issues/1638)) ([2a98f59](https://github.com/yusukensanta/snowmock/commit/2a98f59e385bd2712c526be825ade0398ab00a15))
* **service:** a MERGE that inserts rows writes them to a file of their own. After it, the bytes of the table in SHOW TABLES and INFORMATION_SCHEMA.TABLES and the partitions in EXPLAIN are higher, and a SUM or AVG of FLOAT values can differ in its last digits ([#1612](https://github.com/yusukensanta/snowmock/issues/1612)) ([b40bb5e](https://github.com/yusukensanta/snowmock/commit/b40bb5e9bba950c5f6e33d426ec33daf18bd3fc4))
* **service:** a ROLLBACK that can't be written to the data directory (000013, for example when another server on the same directory writes for more than 5 seconds) leaves the transaction open, so that a second ROLLBACK or a COMMIT ends it. It used to end the transaction and keep its changes ([#1612](https://github.com/yusukensanta/snowmock/issues/1612)) ([b40bb5e](https://github.com/yusukensanta/snowmock/commit/b40bb5e9bba950c5f6e33d426ec33daf18bd3fc4))
* **service:** a Snowflake Scripting block that ends with its transaction open (`090232`) takes back what it changed in a temporary table, too. Before, those changes stayed, while permanent tables were rolled back ([#1633](https://github.com/yusukensanta/snowmock/issues/1633)) ([10361ab](https://github.com/yusukensanta/snowmock/commit/10361abfa66b58b92653cb704bf0721cd0a72bc3))
* **service:** with USE_VECTORIZED_SCANNER = TRUE, a VARCHAR column gets the hexadecimal digits of Parquet bytes and a BINARY column the bytes themselves, where both read them as text. With ON_ERROR = CONTINUE or SKIP_FILE, rows that are now errors aren't loaded ([#1592](https://github.com/yusukensanta/snowmock/issues/1592)) ([bef1ded](https://github.com/yusukensanta/snowmock/commit/bef1ded54e12368d1e18aafb5455dffa1d887918))
* **sql:** a column of a recursive CTE that its anchor and steps write as numbers has the type that holds them, as on Snowflake: 7 and 100 are a NUMBER(3,0) and 1.25 and 2.5 a NUMBER(3,2), where 0.24.0 had NUMBER(38,0) and NUMBER(38,2). One that the steps set to NULL keeps the anchor's type, and is a FLOAT in a UNION with a FLOAT, where 0.24.0 had a NUMBER(38,15) ([#1593](https://github.com/yusukensanta/snowmock/issues/1593)) ([65247d8](https://github.com/yusukensanta/snowmock/commit/65247d8ea3445762eda52b4632dece657c586742))
* **sql:** a whole number alone has the type of its digits, as on Snowflake: SELECT 7 a, 100 b FROM t is NUMBER(1,0) and NUMBER(3,0), where 0.24.0 had NUMBER(38,0). So do the columns of a VALUES list, SUM(1), which is NUMBER(13,0), and what is computed from such columns. It shows in DESCRIBE, INFORMATION_SCHEMA, GET_DDL, SYSTEM$TYPEOF and the result's metadata; the values are the same. Tables that exist keep their types; a view is read with the new types, and DESCRIBE shows them once it is created again ([#1589](https://github.com/yusukensanta/snowmock/issues/1589)) ([06f803f](https://github.com/yusukensanta/snowmock/commit/06f803f06ec230c395f66494676c1043c39b6ebb))
* **sql:** LAG and LEAD of a number with a default that is a string with blanks around a number, such as LAG(7, 1, ' 5 '), give a NUMBER(18,5), as on Snowflake: 5.00000, where 0.24.0 gave 5 ([#1589](https://github.com/yusukensanta/snowmock/issues/1589)) ([06f803f](https://github.com/yusukensanta/snowmock/commit/06f803f06ec230c395f66494676c1043c39b6ebb))
* **sql:** SHOW and DESCRIBE of a packages or backup policy now list the comment and the properties written behind LANGUAGE PYTHON or WITH RETENTION LOCK. A policy that already exists is unchanged ([#1616](https://github.com/yusukensanta/snowmock/issues/1616)) ([0676317](https://github.com/yusukensanta/snowmock/commit/0676317607d5b88514e05dd3e963033a31a138d4))
* **sql:** TO_CHAR(NULL, NULL) fails with 000939 instead of 001026 ([#1602](https://github.com/yusukensanta/snowmock/issues/1602)) ([257b305](https://github.com/yusukensanta/snowmock/commit/257b305e0eb58b8dd445e648157d2db098a1989a))
* **sql:** two calls of UUID_STRING() or RANDOM() written in equal aggregates, window functions or scalar subqueries, such as (select random()) = (select random()), now give different values, as on Snowflake; before, they gave one ([#1578](https://github.com/yusukensanta/snowmock/issues/1578)) ([7ae5602](https://github.com/yusukensanta/snowmock/commit/7ae5602738eb80701e3f1d14e262894f6d9d8587))


### Statements Refused Now

* **exec:** `AS_INTEGER` and `AS_TIMESTAMP_NTZ`, `_LTZ`, `_TZ` of an `ARRAY` or `OBJECT` gave `NULL` and now fail with `001007`, as on Snowflake ([#1639](https://github.com/yusukensanta/snowmock/issues/1639)) ([8f04b6e](https://github.com/yusukensanta/snowmock/commit/8f04b6eb136da5e76705a9a72675f3bb30047c52))
* **exec:** a call with arguments that its function refuses, where only something like `IS NULL` or a cast holds it (`current_date('x') IS NOT NULL`, `ARRAY_SIZE(<timestamp>) IS NULL`), now fails with the function's code (000938, 000939, 001044, 001046, 001813, 001815), also when a view, SQL function or column default that holds it is used ([#1636](https://github.com/yusukensanta/snowmock/issues/1636)) ([35a2f79](https://github.com/yusukensanta/snowmock/commit/35a2f79fbd3646ec5e4ef77d04adf23b9e249206))
* **exec:** a column made from such a NULLIF by CREATE TABLE … AS SELECT is a NUMBER, so a later write that does not fit fails (100046) ([#1584](https://github.com/yusukensanta/snowmock/issues/1584)) ([1f8a4fb](https://github.com/yusukensanta/snowmock/commit/1f8a4fbd563d3a3295c8db8d3b65181d7f0885d3))
* **exec:** a column that CREATE TABLE … AS SELECT makes from NULLIF of two numbers is as narrow as that type, so writing a number with more digits into it fails with 100046, as on Snowflake. Cast it in the SELECT, as in NULLIF(n, 0)::NUMBER(38,0), for a wider column. Tables that exist keep their types ([#1579](https://github.com/yusukensanta/snowmock/issues/1579)) ([645145b](https://github.com/yusukensanta/snowmock/commit/645145bdfd0d25beeced3ef7437c502a4c2245a8))
* **exec:** a comparison or another predicate, such as i = 1 or s LIKE 'a%', as the default of LAG or LEAD beside a number or a text is 001038, as on Snowflake. Cast it, as in (i = 1)::BOOLEAN, to keep the BOOLEAN answer ([#1615](https://github.com/yusukensanta/snowmock/issues/1615)) ([ba902db](https://github.com/yusukensanta/snowmock/commit/ba902db340005be6c48cc4a7ac09c4fd76ba718f))
* **exec:** a text of a number with more than 13 digits before the point in a set operation beside `ASCII` fails with `100039`, as on Snowflake ([#1640](https://github.com/yusukensanta/snowmock/issues/1640)) ([12e6943](https://github.com/yusukensanta/snowmock/commit/12e6943a37002f8637e3ff2b3feb727849d1a1fb))
* **exec:** an `UNPIVOT` over columns that two of these give with different widths, such as `LENGTH` and `ASCII`, fails with `001090`, as on Snowflake ([#1640](https://github.com/yusukensanta/snowmock/issues/1640)) ([12e6943](https://github.com/yusukensanta/snowmock/commit/12e6943a37002f8637e3ff2b3feb727849d1a1fb))
* **exec:** an UNPIVOT over NULLIF columns whose types differ, such as NULLIF(a, 0) and NULLIF(b, 0) over a NUMBER(5,0) and a NUMBER(7,0), fails with 001090, as on Snowflake. Cast the columns to one type ([#1579](https://github.com/yusukensanta/snowmock/issues/1579)) ([645145b](https://github.com/yusukensanta/snowmock/commit/645145bdfd0d25beeced3ef7437c502a4c2245a8))
* **exec:** arithmetic or SUM over such a NULLIF that needs more than 38 digits (100046, 100058), and an UNPIVOT of two such results of different types (001090) ([#1584](https://github.com/yusukensanta/snowmock/issues/1584)) ([1f8a4fb](https://github.com/yusukensanta/snowmock/commit/1f8a4fbd563d3a3295c8db8d3b65181d7f0885d3))
* **exec:** UNION BY NAME, or a UNION through SELECT *, of such a NULLIF with a FLOAT too large for the NUMBER (SNOWMOCK-0001). Cast the NULLIF with ::FLOAT ([#1584](https://github.com/yusukensanta/snowmock/issues/1584)) ([1f8a4fb](https://github.com/yusukensanta/snowmock/commit/1f8a4fbd563d3a3295c8db8d3b65181d7f0885d3))
* **exec:** with BINARY_AS_TEXT = FALSE, a COPY of Parquet bytes into a NUMBER, FLOAT, BOOLEAN, date, time or timestamp column, where their hexadecimal digits were read as a value (100071). Load them into a BINARY or VARCHAR column ([#1588](https://github.com/yusukensanta/snowmock/issues/1588)) ([141f2f0](https://github.com/yusukensanta/snowmock/commit/141f2f05925e9c9068a99dc2914680ebb5fd1331))
* **service:** CREATE VIEW over a hierarchy that is a syntax error, such as NOCYCLE or GROUP BY (001003), or with SYS_CONNECT_BY_PATH in an aggregate (002139) ([#1626](https://github.com/yusukensanta/snowmock/issues/1626)) ([92f0e04](https://github.com/yusukensanta/snowmock/commit/92f0e04a85e2e4b83a9a7d5266358eef6c43bfbc))
* **service:** CREATE VIEW over an append-only stream whose query names a column that the stream doesn't have (000904), gives two columns one name (002025), leaves an expression without a name (002022) or has another number of columns than the view's list (002026), as Snowflake refuses it. Such a view was made and could never be read ([#1628](https://github.com/yusukensanta/snowmock/issues/1628)) ([6ee50da](https://github.com/yusukensanta/snowmock/commit/6ee50da91ce66416fb9f9a7dd90627e6c15f5420))
* **service:** CREATE VIEW over an append-only stream whose table was dropped or replaced (091901, or 002037 through another view), as Snowflake refuses it. Such a view was made and could not be read ([#1628](https://github.com/yusukensanta/snowmock/issues/1628)) ([6ee50da](https://github.com/yusukensanta/snowmock/commit/6ee50da91ce66416fb9f9a7dd90627e6c15f5420))
* **service:** CREATE VIEW with a SAMPLE of an append-only stream (095212), as Snowflake refuses it. Such a view was made and could never be read ([#1628](https://github.com/yusukensanta/snowmock/issues/1628)) ([6ee50da](https://github.com/yusukensanta/snowmock/commit/6ee50da91ce66416fb9f9a7dd90627e6c15f5420))
* **service:** with USE_VECTORIZED_SCANNER = TRUE, a COPY of Parquet bytes into a NUMBER, FLOAT, BOOLEAN, date, time or timestamp column, where they were read as text (100071). Without the option they are still text ([#1592](https://github.com/yusukensanta/snowmock/issues/1592)) ([bef1ded](https://github.com/yusukensanta/snowmock/commit/bef1ded54e12368d1e18aafb5455dffa1d887918))
* **sql:** a cast of a column that is a whole number to DATE, TIME or BINARY, such as n::DATE over SELECT 100 n, fails with 000013. Snowflake refuses it too ([#1589](https://github.com/yusukensanta/snowmock/issues/1589)) ([06f803f](https://github.com/yusukensanta/snowmock/commit/06f803f06ec230c395f66494676c1043c39b6ebb))
* **sql:** a column that CREATE TABLE … AS SELECT makes from a whole number takes no more digits than it has, so 0 AS attempts is a NUMBER(1,0) and writing 10 into it fails with 100046, as on Snowflake. Write 0::INT AS attempts for a wide column. The same holds for columns from VALUES and from a view of literals ([#1589](https://github.com/yusukensanta/snowmock/issues/1589)) ([06f803f](https://github.com/yusukensanta/snowmock/commit/06f803f06ec230c395f66494676c1043c39b6ebb))
* **sql:** a column that CREATE TABLE … AS SELECT makes from such a column of a recursive CTE takes no more digits than its type, and a larger later write fails with 100046, as on Snowflake. Write 7::INT in the anchor for a wide column ([#1593](https://github.com/yusukensanta/snowmock/issues/1593)) ([65247d8](https://github.com/yusukensanta/snowmock/commit/65247d8ea3445762eda52b4632dece657c586742))
* **sql:** a comma directly behind LANGUAGE PYTHON, WITH RETENTION LOCK or a backup policy's TAG list is 001003 ([#1616](https://github.com/yusukensanta/snowmock/issues/1616)) ([0676317](https://github.com/yusukensanta/snowmock/commit/0676317607d5b88514e05dd3e963033a31a138d4))
* **sql:** a quoted "$n" that several sources of a FROM, or the target and source of an UPDATE, DELETE or MERGE, can give by place or by name (002028). Put the source's alias in front of it ([#1577](https://github.com/yusukensanta/snowmock/issues/1577)) ([892c916](https://github.com/yusukensanta/snowmock/commit/892c9169daa0c519e70e0deaab9aff11352a603f))
* **sql:** a script or procedure that catches the error of a query of a stream in an exception handler now fails (SNOWMOCK-0001): snowmock can't read streams, and no handler catches that ([#1576](https://github.com/yusukensanta/snowmock/issues/1576)) ([53444d6](https://github.com/yusukensanta/snowmock/commit/53444d6f1a9a312e573f6df2d4b6a1e785ade811))
* **sql:** a VALUES list, also in INSERT, fails with 002014 as on Snowflake for calls of numeric, string, hashing, encoding and regular expression functions, for RLIKE and ILIKE, for CEIL and TRUNC of a fraction or with a scale, and for DAYNAME, MONTHNAME, QUARTER and the _FROM_PARTS functions, also for the keyword DEFAULT of a column with such a default. Write INSERT ... SELECT instead. A view with such a list fails with 002037 when it is read ([#1603](https://github.com/yusukensanta/snowmock/issues/1603)) ([b218419](https://github.com/yusukensanta/snowmock/commit/b218419df74ebfdc17836f5c8038c5612510eb31))
* **sql:** a VALUES list, also in INSERT, with a call of LENGTH, LEN, SQRT, LPAD, DATEDIFF, TIMEDIFF, TIMESTAMPDIFF, ROUND of a fraction or with a scale, REPLACE, MD5, MD5_HEX or HASH fails with 002014 as on Snowflake, also in a subquery of the list and for the keyword DEFAULT of a column with such a default. What folds to another value still runs, as LENGTH(NULL), ROUND(5) or IFF(FALSE, LENGTH('a'), 1) do. Write INSERT ... SELECT instead. A view with such a list, also one made before, fails with 002037 when it is read ([#1598](https://github.com/yusukensanta/snowmock/issues/1598)) ([89eb12c](https://github.com/yusukensanta/snowmock/commit/89eb12c4bae03911a81a5f076a205d6f8907280a))
* **sql:** an UNPIVOT over columns of whole numbers with different digits, such as 1 and 200, fails with 001090, as on Snowflake. Cast them to one type, as in 1::INT and 200::INT ([#1589](https://github.com/yusukensanta/snowmock/issues/1589)) ([06f803f](https://github.com/yusukensanta/snowmock/commit/06f803f06ec230c395f66494676c1043c39b6ebb))
* **sql:** an UNPIVOT over such columns of a recursive CTE with different types fails with 001090, as on Snowflake. Cast them to one type ([#1593](https://github.com/yusukensanta/snowmock/issues/1593)) ([65247d8](https://github.com/yusukensanta/snowmock/commit/65247d8ea3445762eda52b4632dece657c586742))
* **sql:** CONNECT_BY_ROOT * and CONNECT_BY_ROOT t.*, which gave every column (001003); a view stored with one fails when it is read ([#1626](https://github.com/yusukensanta/snowmock/issues/1626)) ([92f0e04](https://github.com/yusukensanta/snowmock/commit/92f0e04a85e2e4b83a9a7d5266358eef6c43bfbc))
* **sql:** CREATE EVENT TABLE with words that Snowflake's grammar has no place for, such as trailing words, a column list or a comma behind CLUSTER BY (001003) ([#1625](https://github.com/yusukensanta/snowmock/issues/1625)) ([289a4c6](https://github.com/yusukensanta/snowmock/commit/289a4c657e1818365ce22dd6bb52b8d291abab3f))
* **sql:** CREATE STREAM on a stream or a materialized view (091063), on a stage without a directory table (393901), without ON (091062), or with a kind of source that Snowflake has no syntax for, such as ON STREAM or ON ICEBERG TABLE, or with a clause between COPY GRANTS and ON (001003) ([#1573](https://github.com/yusukensanta/snowmock/issues/1573)) ([03be63c](https://github.com/yusukensanta/snowmock/commit/03be63ca1bf840f0c6e125a828ff58414c92c7bd))
* **sql:** CREATE STREAM on a table, view, stage or other source that is not there (002003), also with IF NOT EXISTS over a stream that exists, and on a view named as a table, a table named as a view or a materialized view (002203). A script that creates a stream before its source has to create the source first ([#1573](https://github.com/yusukensanta/snowmock/issues/1573)) ([03be63c](https://github.com/yusukensanta/snowmock/commit/03be63ca1bf840f0c6e125a828ff58414c92c7bd))
* **sql:** CREATE TAG with a property written twice (001424) ([#1623](https://github.com/yusukensanta/snowmock/issues/1623)) ([91ce070](https://github.com/yusukensanta/snowmock/commit/91ce070ea8a8697e7f3cb21abe337fde1f5bced0))
* **sql:** CREATE TAG with words that Snowflake's grammar has no place for, such as trailing words, ALLOWED_VALUES behind a property, COPY GRANTS or WITH TAG (001003) ([#1623](https://github.com/yusukensanta/snowmock/issues/1623)) ([91ce070](https://github.com/yusukensanta/snowmock/commit/91ce070ea8a8697e7f3cb21abe337fde1f5bced0))
* **sql:** CREATE VIEW of a SELECT whose * repeats a column name beside LATERAL, FLATTEN or SPLIT_TO_TABLE, such as SELECT *, a FROM t, LATERAL (SELECT 1 b), fails with 002025 as on Snowflake. A view that was made before still reads; give the columns other names to create it again ([#1583](https://github.com/yusukensanta/snowmock/issues/1583)) ([498bfa7](https://github.com/yusukensanta/snowmock/commit/498bfa77586df649322ae791f2e49c774799e221))
* **sql:** CREATE VIEW of a SELECT whose * repeats a column name over a WITH query or set operation that reads VALUES fails with 002025 as on Snowflake. A view that was made before still reads; give the columns other names to create it again ([#1590](https://github.com/yusukensanta/snowmock/issues/1590)) ([785ad05](https://github.com/yusukensanta/snowmock/commit/785ad05e911bf8c1b69fcaccf102f8020f69bc09))
* **sql:** RANDOM, UNIFORM, NORMAL, ZIPF, RANDSTR or UUID_STRING in a VALUES list, such as INSERT INTO t VALUES (UUID_STRING()), and DEFAULT there for a column with such a default, fail with 002014 as on Snowflake; a view over such a list fails with 002037 when read. Use INSERT INTO t SELECT, or leave the column out ([#1582](https://github.com/yusukensanta/snowmock/issues/1582)) ([ce98611](https://github.com/yusukensanta/snowmock/commit/ce98611788c2510a90d6f05b87dedb04b5b31f4f))
* **sql:** TO_CHAR or TO_VARCHAR of a written NULL with a format fails with 000939 as on Snowflake, where it gave NULL; this includes a NULL that a client writes into the text of a statement, as the Python connector does for None. Write NULL::NUMBER. A view or function with it fails when used, a column DEFAULT with it is refused ([#1602](https://github.com/yusukensanta/snowmock/issues/1602)) ([257b305](https://github.com/yusukensanta/snowmock/commit/257b305e0eb58b8dd445e648157d2db098a1989a))
* **sql:** words that mean nothing behind ALTER USER ... RESET PASSWORD or ABORT ALL QUERIES, ALTER ALERT ... MODIFY CONDITION EXISTS (...), or ADD or REMOVE FILES (...) of an external table are 001003 ([#1616](https://github.com/yusukensanta/snowmock/issues/1616)) ([0676317](https://github.com/yusukensanta/snowmock/commit/0676317607d5b88514e05dd3e963033a31a138d4))
* **sql:** words that mean nothing behind CREATE of an authentication policy, backup policy, packages policy, contact, database role or Git repository are 001003, also a WITH CONTACT clause there, as on Snowflake ([#1616](https://github.com/yusukensanta/snowmock/issues/1616)) ([0676317](https://github.com/yusukensanta/snowmock/commit/0676317607d5b88514e05dd3e963033a31a138d4))

## [0.24.0](https://github.com/yusukensanta/snowmock/compare/v0.23.0...v0.24.0) (2026-12-31)


### Features

* **exec:** a tuple IN a subquery takes VARIANT, OBJECT and ARRAY parts ([#1493](https://github.com/yusukensanta/snowmock/issues/1493)) ([fdf9a62](https://github.com/yusukensanta/snowmock/commit/fdf9a628b01b45a9e6313f276ab443dc55706036))
* **service:** CREATE OR ALTER TABLE adds and drops columns of a table that exists ([#1505](https://github.com/yusukensanta/snowmock/issues/1505)) ([2b67664](https://github.com/yusukensanta/snowmock/commit/2b676644fda600e0cbc6b94eeddb9ff8ab1a471a))
* **service:** SHOW TAGS has allowed_values, propagate, on_conflict and multi_value ([#1481](https://github.com/yusukensanta/snowmock/issues/1481)) ([5a34abc](https://github.com/yusukensanta/snowmock/commit/5a34abce0b05134fb705db1beead88ab144f1284))
* **sql:** a UUID keeps its type in a VARIANT, an OBJECT or an ARRAY ([#1558](https://github.com/yusukensanta/snowmock/issues/1558)) ([e21b978](https://github.com/yusukensanta/snowmock/commit/e21b9782cf5b0a939d6e30669b276c7447eaa3d2))
* **sql:** FROM … RESAMPLE adds the missing steps, with PARTITION BY ([#1539](https://github.com/yusukensanta/snowmock/issues/1539)) ([8c4887a](https://github.com/yusukensanta/snowmock/commit/8c4887aa00716a4fe68f1148d7b896bba7d32e77))
* **sql:** level in WHERE beside a hierarchy list that reads the level ([#1483](https://github.com/yusukensanta/snowmock/issues/1483)) ([2d2ec61](https://github.com/yusukensanta/snowmock/commit/2d2ec61b14a6b778d71f568f08702c0e071fa93b))
* **sql:** METADATA_COLUMNS of RESAMPLE ([#1544](https://github.com/yusukensanta/snowmock/issues/1544)) ([9c3bb1b](https://github.com/yusukensanta/snowmock/commit/9c3bb1b688bcdd9c302306db74fb5e2e88f310d0))
* **sql:** PRIOR inside brackets in CONNECT BY ([#1535](https://github.com/yusukensanta/snowmock/issues/1535)) ([7c2bc40](https://github.com/yusukensanta/snowmock/commit/7c2bc40286ac3971043651f03b9d2909e2132914))
* **sql:** RESAMPLE over a FLOAT column ([#1548](https://github.com/yusukensanta/snowmock/issues/1548)) ([3b8d6cd](https://github.com/yusukensanta/snowmock/commit/3b8d6cdbd28d07f067d15d55ed095998b88fcf33))
* **sql:** RESAMPLE over a TIMESTAMP_LTZ or TIMESTAMP_TZ column ([#1563](https://github.com/yusukensanta/snowmock/issues/1563)) ([d3a2baf](https://github.com/yusukensanta/snowmock/commit/d3a2baf79278b2ad449dbdf392366d3af0a0f5d8))
* **sql:** the pipe operator in blocks and EXECUTE IMMEDIATE ([#1517](https://github.com/yusukensanta/snowmock/issues/1517)) ([8959e12](https://github.com/yusukensanta/snowmock/commit/8959e12e4555bad8ef8ceb1611c63a6dca0b939c))
* **sql:** the UUID data type ([#1554](https://github.com/yusukensanta/snowmock/issues/1554)) ([a40c01e](https://github.com/yusukensanta/snowmock/commit/a40c01e52787bfbc8fc7a6b061520bf4dfd9bfd7))
* **sql:** TO_UUID, TRY_TO_UUID, UUIDV7 and the time of a UUID ([#1565](https://github.com/yusukensanta/snowmock/issues/1565)) ([4b94272](https://github.com/yusukensanta/snowmock/commit/4b94272a39d61967ce12393c49388d38dc40e0cd))
* **storage:** a UUID column goes to a Parquet file and back ([#1569](https://github.com/yusukensanta/snowmock/issues/1569)) ([08429ac](https://github.com/yusukensanta/snowmock/commit/08429ac22cb73ea9628fc5d841d8e8240d328059))


### Bug Fixes

* **catalog:** a column type of a later version fails only its own table ([#1549](https://github.com/yusukensanta/snowmock/issues/1549)) ([52ca063](https://github.com/yusukensanta/snowmock/commit/52ca063c6640e6cbbc5eefc629b6e5c86752baee))
* **exec:** a join's batch of no rows no longer panics a function ([#1498](https://github.com/yusukensanta/snowmock/issues/1498)) ([#1515](https://github.com/yusukensanta/snowmock/issues/1515)) ([41f03ac](https://github.com/yusukensanta/snowmock/commit/41f03acd73f5133d934548110566ecdd875b2b48))
* **exec:** a recursive step joined by OR reads the rows fed back ([#1531](https://github.com/yusukensanta/snowmock/issues/1531)) ([753610f](https://github.com/yusukensanta/snowmock/commit/753610fc39cac54411d07fc3078e1d85e3a312f6))
* **exec:** a text conditional has its longest branch's length ([#1484](https://github.com/yusukensanta/snowmock/issues/1484)) ([91e1f17](https://github.com/yusukensanta/snowmock/commit/91e1f178f2944cba535d898766a25f94432a3a81))
* **exec:** a tuple NOT IN a subquery reads a NULL as Snowflake does ([#1469](https://github.com/yusukensanta/snowmock/issues/1469)) ([12520b7](https://github.com/yusukensanta/snowmock/commit/12520b7c8cbb5e3f354a4eb7096a46b138a699b1))
* **exec:** an integer literal in GREATEST and LEAST counts by its digits ([#1497](https://github.com/yusukensanta/snowmock/issues/1497)) ([02eb79e](https://github.com/yusukensanta/snowmock/commit/02eb79e6ba94dfa99e59f3155933ad2088116423))
* **exec:** ASOF JOIN takes FLOAT keys and compares a NUMBER with a FLOAT as FLOAT ([#1512](https://github.com/yusukensanta/snowmock/issues/1512)) ([16e219e](https://github.com/yusukensanta/snowmock/commit/16e219e17282e70adbc5b3d13eaeb1e627d5ea3f))
* **exec:** IFF and MERGE take a text that LOWER made longer ([#1486](https://github.com/yusukensanta/snowmock/issues/1486)) ([28ace54](https://github.com/yusukensanta/snowmock/commit/28ace5457ae1e50aa3192bb614a98b604dff7cfc))
* **exec:** NOT over IN or = ANY keeps unknown rows in JOIN ON, CASE WHEN and IFF ([#1526](https://github.com/yusukensanta/snowmock/issues/1526)) ([b630715](https://github.com/yusukensanta/snowmock/commit/b630715919967c0e82e1007c6c15e5891c0ea3e6))
* **exec:** NTILE of a value that is no number fails with 001044 ([#1504](https://github.com/yusukensanta/snowmock/issues/1504)) ([1d66a5c](https://github.com/yusukensanta/snowmock/commit/1d66a5ce98c7f6a6166411248546b0fd5924e158))
* **exec:** NTILE takes any constant number ([#1489](https://github.com/yusukensanta/snowmock/issues/1489)) ([8dee7d1](https://github.com/yusukensanta/snowmock/commit/8dee7d129130e19dafdd939bf14c00007851f614))
* **exec:** NULL op ALL over literal VALUES is FALSE, as on Snowflake ([#1506](https://github.com/yusukensanta/snowmock/issues/1506)) ([a723b95](https://github.com/yusukensanta/snowmock/commit/a723b9514d940b0b082fc93f3892ba54ad129722))
* **exec:** ROLLUP, CUBE and GROUPING SETS give no grand total over no rows ([#1514](https://github.com/yusukensanta/snowmock/issues/1514)) ([e239716](https://github.com/yusukensanta/snowmock/commit/e23971659746f571cd2236c6385e5b1b76ade07e))
* **exec:** the bit functions count a cast to INT as 38 digits ([#1518](https://github.com/yusukensanta/snowmock/issues/1518)) ([4b9f34e](https://github.com/yusukensanta/snowmock/commit/4b9f34e625cc748a778c4ea7caea2e7af31bcdc4))
* **protocol:** semi-structured columns have no length, and PUT quotes a refused boolean as written ([#1519](https://github.com/yusukensanta/snowmock/issues/1519)) ([9ed1fca](https://github.com/yusukensanta/snowmock/commit/9ed1fca41be648db1d8e226c366c2b4473c4c3b7))
* **server:** a GET that finds no file is a transfer of no files ([#1488](https://github.com/yusukensanta/snowmock/issues/1488)) ([3f8f9e3](https://github.com/yusukensanta/snowmock/commit/3f8f9e3dc5197d6f502ac221b4c15ecdd6610a29))
* **server:** blocks and calls that may wait for a table take no shared thread ([#1551](https://github.com/yusukensanta/snowmock/issues/1551)) ([f04c9c4](https://github.com/yusukensanta/snowmock/commit/f04c9c4c0e7327a952ec8ac7af7c51fc8d292498))
* **service:** $n in an argument of a SQL function names the caller's column ([#1528](https://github.com/yusukensanta/snowmock/issues/1528)) ([3852380](https://github.com/yusukensanta/snowmock/commit/3852380e0f836115f0fd1ba41f67a12e41938ace))
* **service:** a finalizer with predecessors, followers or a schedule is refused ([#1516](https://github.com/yusukensanta/snowmock/issues/1516)) ([64bab09](https://github.com/yusukensanta/snowmock/commit/64bab094fc6230cec6397aab6d90ca856bf66bbc))
* **service:** a task takes no invalid SCHEDULE, and only a root overlaps ([#1540](https://github.com/yusukensanta/snowmock/issues/1540)) ([a863252](https://github.com/yusukensanta/snowmock/commit/a863252c3b455606935a6955fdcecc47fc3b9ad3))
* **service:** finalizers that Snowflake refuses are refused ([#1500](https://github.com/yusukensanta/snowmock/issues/1500)) ([e9d83cd](https://github.com/yusukensanta/snowmock/commit/e9d83cd20e597a26299966b6e5a0a97057bfb405))
* **sql:** $n in the body of a SQL function is a place among the body's sources ([#1480](https://github.com/yusukensanta/snowmock/issues/1480)) ([904b0bc](https://github.com/yusukensanta/snowmock/commit/904b0bcaf314eecaf6e869f2662b326ba78c7cce))
* **sql:** $n reads the column in its place where a source repeats a name ([#1513](https://github.com/yusukensanta/snowmock/issues/1513)) ([fc4be1a](https://github.com/yusukensanta/snowmock/commit/fc4be1a6bfe8cae81ef6d8612b774138cad9c13b))
* **sql:** $n without a result is refused as Snowflake refuses it, and a stage path hides no -&gt;&gt; ([#1532](https://github.com/yusukensanta/snowmock/issues/1532)) ([b6a6ea6](https://github.com/yusukensanta/snowmock/commit/b6a6ea67972d7bf71eb99db8352d2dbc99fe7a46))
* **sql:** a CONNECT BY condition that connects nothing is 001108 ([#1555](https://github.com/yusukensanta/snowmock/issues/1555)) ([fe86ae8](https://github.com/yusukensanta/snowmock/commit/fe86ae859da8cd1db68d605876e975f0729e3248))
* **sql:** a function body takes no $n of the statement for its own column ([#1547](https://github.com/yusukensanta/snowmock/issues/1547)) ([45d98ef](https://github.com/yusukensanta/snowmock/commit/45d98ef0dbd73701773f64c5e189af4fcfc19af6))
* **sql:** a materialized view, dynamic or hybrid table can't name a column twice ([#1492](https://github.com/yusukensanta/snowmock/issues/1492)) ([9f0c344](https://github.com/yusukensanta/snowmock/commit/9f0c3444d87c5df77123f569fb029a3857c67cba))
* **sql:** a number in ROLLUP, CUBE or GROUPING SETS is a position ([#1522](https://github.com/yusukensanta/snowmock/issues/1522)) ([9929b81](https://github.com/yusukensanta/snowmock/commit/9929b814c44aa80e60fc500f7a0419fa9c63a578))
* **sql:** a number in ROLLUP, CUBE or GROUPING SETS that names no key is refused ([#1533](https://github.com/yusukensanta/snowmock/issues/1533)) ([3f4dac2](https://github.com/yusukensanta/snowmock/commit/3f4dac2533cb3dce513204316874ed6e3c3c9bbe))
* **sql:** a variable or a bind in a chain of the pipe operator is 000904 ([#1521](https://github.com/yusukensanta/snowmock/issues/1521)) ([b79e1d6](https://github.com/yusukensanta/snowmock/commit/b79e1d6f815ffa406d882ab6adb095629d066f6e))
* **sql:** a view over a hierarchy reads SELECT-list names in WHERE ([#1552](https://github.com/yusukensanta/snowmock/issues/1552)) ([2f11e9d](https://github.com/yusukensanta/snowmock/commit/2f11e9dc8aeb8870ccb14cce7ae4bec58c97ff75))
* **sql:** a wildcard beside a repeated name reads a CTE through another * ([#1529](https://github.com/yusukensanta/snowmock/issues/1529)) ([96b0478](https://github.com/yusukensanta/snowmock/commit/96b047841a46150cff477a3b252e94bfabbfe087))
* **sql:** a wildcard beside a repeated name reads a table through CTEs ([#1541](https://github.com/yusukensanta/snowmock/issues/1541)) ([b066eb2](https://github.com/yusukensanta/snowmock/commit/b066eb2445477db4a31bbce3b44b274b799234c9))
* **sql:** a wildcard beside a repeated name reads set operations and inner WITH ([#1567](https://github.com/yusukensanta/snowmock/issues/1567)) ([a8a9355](https://github.com/yusukensanta/snowmock/commit/a8a9355930b915b5a357def39522af8ec1d83d8d))
* **sql:** ALTER of a tag or a policy refuses what Snowflake refuses ([#1490](https://github.com/yusukensanta/snowmock/issues/1490)) ([6198d2a](https://github.com/yusukensanta/snowmock/commit/6198d2aa439ae1627ff2fbdb7cae5fc6a28661cc))
* **sql:** ALTER with an action that no type has is refused ([#1496](https://github.com/yusukensanta/snowmock/issues/1496)) ([f3999a9](https://github.com/yusukensanta/snowmock/commit/f3999a9e0d0d2494511b0d906043aaea74bd6bbb))
* **sql:** an alias that two items have is ambiguous in HAVING and QUALIFY ([#1495](https://github.com/yusukensanta/snowmock/issues/1495)) ([3cbdb93](https://github.com/yusukensanta/snowmock/commit/3cbdb9373e2338caa7144744e3cff5cd6ff05aac))
* **sql:** CREATE SECRET takes no words that mean nothing ([#1559](https://github.com/yusukensanta/snowmock/issues/1559)) ([3d06896](https://github.com/yusukensanta/snowmock/commit/3d06896c43b47ac3a33b4b715c30836fa2bab26b))
* **sql:** CREATE STREAM takes only TRUE or FALSE as its booleans ([#1572](https://github.com/yusukensanta/snowmock/issues/1572)) ([b639817](https://github.com/yusukensanta/snowmock/commit/b639817a4b7ee52a61eb40b0f12a8be21fe9ab30))
* **sql:** CREATE TASK takes no property behind AFTER or WHEN ([#1524](https://github.com/yusukensanta/snowmock/issues/1524)) ([09489c1](https://github.com/yusukensanta/snowmock/commit/09489c1bdc4bdb0dd072f67533dd06aedfa25bd5))
* **sql:** DECODE reads an argument with an operator as one value ([#1536](https://github.com/yusukensanta/snowmock/issues/1536)) ([23e3c3c](https://github.com/yusukensanta/snowmock/commit/23e3c3c38a24d221f8947b823bcb96d1c22a8c4a))
* **sql:** DIRECTED JOIN behind a join type ([#1507](https://github.com/yusukensanta/snowmock/issues/1507)) ([2ca6b62](https://github.com/yusukensanta/snowmock/commit/2ca6b624668adb96ce5a42a2ef2a19cdaf172aab))
* **sql:** no computed LIMIT, OFFSET or window position, as on Snowflake ([#1525](https://github.com/yusukensanta/snowmock/issues/1525)) ([5834753](https://github.com/yusukensanta/snowmock/commit/5834753ec2508bdb60775ed72e769b21a4b8eeb7))
* **sql:** NOT, AND and OR read a number or a string as a BOOLEAN ([#1543](https://github.com/yusukensanta/snowmock/issues/1543)) ([337a55e](https://github.com/yusukensanta/snowmock/commit/337a55e93c4e02ddf2ab1c6445b659e5bd751d32))
* **sql:** NTH_VALUE takes FROM FIRST and FROM LAST ([#1501](https://github.com/yusukensanta/snowmock/issues/1501)) ([0af7e4c](https://github.com/yusukensanta/snowmock/commit/0af7e4c46aeaddaa1c182ff09e7532a377beb8e7))
* **sql:** RESAMPLE is refused by name, not as a syntax error ([#1510](https://github.com/yusukensanta/snowmock/issues/1510)) ([be061a0](https://github.com/yusukensanta/snowmock/commit/be061a0d75ecf2a8b96b6953a6a984d96b880c27))
* **sql:** ROLLUP and CUBE with a repeated key are written out as grouping sets ([#1509](https://github.com/yusukensanta/snowmock/issues/1509)) ([77e5143](https://github.com/yusukensanta/snowmock/commit/77e51430dbd8d7a78b460c2dfc0e31da8ffe3517))
* **sql:** TABLE &lt;name&gt; is a query ([#1494](https://github.com/yusukensanta/snowmock/issues/1494)) ([9d2bbe0](https://github.com/yusukensanta/snowmock/commit/9d2bbe0fa987339109af974cb261bec0c45b8ee8))
* **sql:** the clauses behind the source of CREATE STREAM are read ([#1557](https://github.com/yusukensanta/snowmock/issues/1557)) ([938092c](https://github.com/yusukensanta/snowmock/commit/938092c50896afafd76ad8ca4a4bab966f06ff88))
* **sql:** the partitions of a FLOAT RESAMPLE step from the smallest value of all ([#1556](https://github.com/yusukensanta/snowmock/issues/1556)) ([6b49bb4](https://github.com/yusukensanta/snowmock/commit/6b49bb4d5079e7ab7511490550e05f9079a4d397))
* **sql:** the properties behind WITH TAG are read ([#1542](https://github.com/yusukensanta/snowmock/issues/1542)) ([83b3858](https://github.com/yusukensanta/snowmock/commit/83b3858e1db4e27ae9c2af1513ff1ba5eae93b58))
* **sql:** the rows of a hierarchy are numbered once by SEQn and a seeded RANDOM ([#1564](https://github.com/yusukensanta/snowmock/issues/1564)) ([02f7bdc](https://github.com/yusukensanta/snowmock/commit/02f7bdc0ed52de6735a15b4502f4460988d691e0))
* **sql:** UNSET and SET TAG take no words that mean nothing ([#1534](https://github.com/yusukensanta/snowmock/issues/1534)) ([3e7db6f](https://github.com/yusukensanta/snowmock/commit/3e7db6f91a2fb7f576724420c91ac0e7e429634c))
* **sql:** words that mean nothing are refused behind more statements ([#1508](https://github.com/yusukensanta/snowmock/issues/1508)) ([4a0dd5f](https://github.com/yusukensanta/snowmock/commit/4a0dd5fc5c4774697f925a4a41ed29d7c12dd416))
* **sql:** words that mean nothing are refused, and WITH before properties is read ([#1482](https://github.com/yusukensanta/snowmock/issues/1482)) ([cb7e3b4](https://github.com/yusukensanta/snowmock/commit/cb7e3b4e654c73496b0347c1225a2c5f1fedcc30))


### Performance Improvements

* **exec:** prune partitions under conversions between TIMESTAMP_LTZ and zoneless types ([#1485](https://github.com/yusukensanta/snowmock/issues/1485)) ([f7584a0](https://github.com/yusukensanta/snowmock/commit/f7584a0ffc912227708b79dd3d66b6d02212da15))


### Not Readable By Older Versions

* **catalog:** a column whose default calls UUIDV7() gets no value from it in 0.23.0 and older: an INSERT there that leaves the column out fails with 002139. The rest of the table works if it has no UUID column. Before you go back to 0.23.0, drop such defaults ([#1565](https://github.com/yusukensanta/snowmock/issues/1565)) ([4b94272](https://github.com/yusukensanta/snowmock/commit/4b94272a39d61967ce12393c49388d38dc40e0cd))
* **catalog:** a table with a UUID column can't be used by 0.23.0 and older. No value is read wrongly or lost, but there every statement about the table fails (000013), and so do SHOW TABLES, SHOW COLUMNS, INFORMATION_SCHEMA and SHOW GRANTS TO ROLE; a rename of any table reports an error although it was done. Before you go back to 0.23.0, drop tables and views with a UUID column ([#1554](https://github.com/yusukensanta/snowmock/issues/1554)) ([a40c01e](https://github.com/yusukensanta/snowmock/commit/a40c01e52787bfbc8fc7a6b061520bf4dfd9bfd7))
* **storage:** a VARIANT, OBJECT or ARRAY column with a UUID in it can't be read by 0.23.0 and older. A statement there that reads the column fails (000013); one that doesn't works and keeps the value. Nothing is read wrongly or lost. Before you go back to 0.23.0, delete such rows or store the UUID as text (id::VARCHAR) ([#1558](https://github.com/yusukensanta/snowmock/issues/1558)) ([e21b978](https://github.com/yusukensanta/snowmock/commit/e21b9782cf5b0a939d6e30669b276c7447eaa3d2))


### Changed Answers

* **exec:** (a, b) NOT IN (SELECT …) in a condition now keeps no row that has a NULL part, and no row at all when the subquery holds a NULL, as Snowflake does, so SELECT returns fewer rows and DELETE and UPDATE change fewer rows ([#1469](https://github.com/yusukensanta/snowmock/issues/1469)) ([12520b7](https://github.com/yusukensanta/snowmock/commit/12520b7c8cbb5e3f354a4eb7096a46b138a699b1))
* **exec:** a query with ROLLUP, CUBE or GROUPING SETS () over no rows returns no grand-total row, as on Snowflake, where it returned one before ([#1514](https://github.com/yusukensanta/snowmock/issues/1514)) ([e239716](https://github.com/yusukensanta/snowmock/commit/e23971659746f571cd2236c6385e5b1b76ade07e))
* **exec:** BITAND, BITOR, BITXOR, BITNOT and BITSHIFTRIGHT of a value cast to INT or another integer name are NUMBER(38,0), where they were NUMBER(18,0) or NUMBER(19,0). The values are the same ([#1518](https://github.com/yusukensanta/snowmock/issues/1518)) ([4b9f34e](https://github.com/yusukensanta/snowmock/commit/4b9f34e625cc748a778c4ea7caea2e7af31bcdc4))
* **exec:** COALESCE, NVL, NVL2, CASE, IFF and DECODE of text over literals, string functions and VALUES columns report the longest branch's length, not VARCHAR(16777216), in DESCRIBE and SYSTEM$TYPEOF ([#1484](https://github.com/yusukensanta/snowmock/issues/1484)) ([91e1f17](https://github.com/yusukensanta/snowmock/commit/91e1f178f2944cba535d898766a25f94432a3a81))
* **exec:** GREATEST and LEAST of integer literals have the NUMBER of their digits, such as NUMBER(1,0) for GREATEST(1, 2), where it was NUMBER(38,0) ([#1497](https://github.com/yusukensanta/snowmock/issues/1497)) ([02eb79e](https://github.com/yusukensanta/snowmock/commit/02eb79e6ba94dfa99e59f3155933ad2088116423))
* **exec:** in an ASOF join, a NUMBER column beside a FLOAT column in ON or MATCH_CONDITION is compared as a FLOAT, as on Snowflake, so numbers that are one FLOAT, such as 2^53 and 2^53+1, are now equal there and another row can be matched ([#1512](https://github.com/yusukensanta/snowmock/issues/1512)) ([16e219e](https://github.com/yusukensanta/snowmock/commit/16e219e17282e70adbc5b3d13eaeb1e627d5ea3f))
* **exec:** NOT over IN or = ANY of a subquery in JOIN ON, in a CASE WHEN or in the condition of IFF keeps the rows whose comparison is unknown, as on Snowflake; SELECT, UPDATE, DELETE and MERGE with such a condition can take more rows ([#1526](https://github.com/yusukensanta/snowmock/issues/1526)) ([b630715](https://github.com/yusukensanta/snowmock/commit/b630715919967c0e82e1007c6c15e5891c0ea3e6))
* **exec:** x op ALL (...) over a column of literal VALUES without a NULL is FALSE where x is a NULL column value (was NULL), so a NOT over it keeps the row, also in DELETE and UPDATE ([#1506](https://github.com/yusukensanta/snowmock/issues/1506)) ([a723b95](https://github.com/yusukensanta/snowmock/commit/a723b9514d940b0b082fc93f3892ba54ad129722))
* **protocol:** a VARIANT, OBJECT or ARRAY result column has no length and no byteLength, as on Snowflake: the Python connector's internal_size is None, not 16777216 ([#1519](https://github.com/yusukensanta/snowmock/issues/1519)) ([9ed1fca](https://github.com/yusukensanta/snowmock/commit/9ed1fca41be648db1d8e226c366c2b4473c4c3b7))
* **server:** a `GET` that finds no file now raises `253006` in the Python connector, as on Snowflake, where it gave an empty result ([#1488](https://github.com/yusukensanta/snowmock/issues/1488)) ([3f8f9e3](https://github.com/yusukensanta/snowmock/commit/3f8f9e3dc5197d6f502ac221b4c15ecdd6610a29))
* **server:** a Node.js `GET` that finds no file and stands behind a comment now fails, as one that finds files does, where it gave no rows ([#1488](https://github.com/yusukensanta/snowmock/issues/1488)) ([3f8f9e3](https://github.com/yusukensanta/snowmock/commit/3f8f9e3dc5197d6f502ac221b4c15ecdd6610a29))
* **service:** `DROP TASK` of a root takes `FINALIZE` from its finalizer, so a task made again under the name has none ([#1500](https://github.com/yusukensanta/snowmock/issues/1500)) ([e9d83cd](https://github.com/yusukensanta/snowmock/commit/e9d83cd20e597a26299966b6e5a0a97057bfb405))
* **service:** a table function called with $n in its arguments, whose body reads a table, takes the column of the calling statement, as on Snowflake, where it took one of the body's table ([#1528](https://github.com/yusukensanta/snowmock/issues/1528)) ([3852380](https://github.com/yusukensanta/snowmock/commit/3852380e0f836115f0fd1ba41f67a12e41938ace))
* **service:** ALTER TAG ... SET ALLOWED_VALUES replaces the values of the tag; it succeeded and changed nothing. GET_DDL and DESCRIBE of a masking policy or a row access policy answer as before after SET TAG; GET_DDL was refused ([#1490](https://github.com/yusukensanta/snowmock/issues/1490)) ([6198d2a](https://github.com/yusukensanta/snowmock/commit/6198d2aa439ae1627ff2fbdb7cae5fc6a28661cc))
* **service:** ALTER TAG with ADD, DROP or UNSET ALLOWED_VALUES takes effect on a tag that has MULTI_VALUE or PROPAGATE behind its values, and SHOW TAGS shows the comment of such a tag. The ALTER succeeded and changed nothing ([#1481](https://github.com/yusukensanta/snowmock/issues/1481)) ([5a34abc](https://github.com/yusukensanta/snowmock/commit/5a34abce0b05134fb705db1beead88ab144f1284))
* **service:** SHOW TAGS has four more columns, as on Snowflake: allowed_values stands in front of owner_role_type, and propagate, on_conflict and multi_value behind it. Code that reads the row by position has to change. For a tag that v0.22.0 or earlier made, allowed_values is NULL until the tag is made again with CREATE OR REPLACE ([#1481](https://github.com/yusukensanta/snowmock/issues/1481)) ([5a34abc](https://github.com/yusukensanta/snowmock/commit/5a34abce0b05134fb705db1beead88ab144f1284))
* **sql:** a COMMENT behind ON TABLE of CREATE STREAM is kept; it was lost. A stream that already exists shows none until it is created again ([#1557](https://github.com/yusukensanta/snowmock/issues/1557)) ([938092c](https://github.com/yusukensanta/snowmock/commit/938092c50896afafd76ad8ca4a4bab966f06ff88))
* **sql:** a number in ROLLUP, CUBE or GROUPING SETS is now a position in the SELECT list, as on Snowflake, where it was a constant: a constant or volatile item named that way is NULL in total rows, and a column named both ways is one key ([#1522](https://github.com/yusukensanta/snowmock/issues/1522)) ([9929b81](https://github.com/yusukensanta/snowmock/commit/9929b814c44aa80e60fc500f7a0419fa9c63a578))
* **sql:** a view over a CONNECT BY whose rows or condition use SEQn or a seeded RANDOM gives one number for each source row, as on Snowflake (SEQn then counts as there; the values of RANDOM stay snowmock's own); before, the rows were numbered again at each level ([#1564](https://github.com/yusukensanta/snowmock/issues/1564)) ([02f7bdc](https://github.com/yusukensanta/snowmock/commit/02f7bdc0ed52de6735a15b4502f4460988d691e0))
* **sql:** ALTER ... UNSET TAG no longer removes a property with the tag's name, such as the comment for UNSET TAG comment ([#1534](https://github.com/yusukensanta/snowmock/issues/1534)) ([3e7db6f](https://github.com/yusukensanta/snowmock/commit/3e7db6f91a2fb7f576724420c91ac0e7e429634c))
* **sql:** CREATE STAGE keeps a COMMENT written behind TAG (...), which was lost ([#1482](https://github.com/yusukensanta/snowmock/issues/1482)) ([cb7e3b4](https://github.com/yusukensanta/snowmock/commit/cb7e3b4e654c73496b0347c1225a2c5f1fedcc30))
* **sql:** CREATE WAREHOUSE ... WITH and CREATE RESOURCE MONITOR ... WITH now apply the properties behind WITH (size, auto suspend, initially suspended, comment, credit quota and so on), which were ignored ([#1482](https://github.com/yusukensanta/snowmock/issues/1482)) ([cb7e3b4](https://github.com/yusukensanta/snowmock/commit/cb7e3b4e654c73496b0347c1225a2c5f1fedcc30))
* **sql:** DECODE with an argument or a search value written with NOT, AND, OR or IS, such as DECODE(NOT x, ...), DECODE(x AND y, ...) or DECODE(NOT n, ...) over a number, also in a stored view, gives Snowflake's answer; before, it could give the result of another branch ([#1536](https://github.com/yusukensanta/snowmock/issues/1536)) ([23e3c3c](https://github.com/yusukensanta/snowmock/commit/23e3c3c38a24d221f8947b823bcb96d1c22a8c4a))
* **sql:** properties written behind WITH TAG of a CREATE, such as a task's schedule and warehouse or a comment, are now kept; they were lost. An object that already exists keeps its empty properties until it is created again ([#1542](https://github.com/yusukensanta/snowmock/issues/1542)) ([83b3858](https://github.com/yusukensanta/snowmock/commit/83b3858e1db4e27ae9c2af1513ff1ba5eae93b58))
* **sql:** the properties of CREATE SECRET ... WITH TYPE = ... are read, so DESCRIBE shows them (keys and passwords masked). A secret that already exists is unchanged ([#1559](https://github.com/yusukensanta/snowmock/issues/1559)) ([3d06896](https://github.com/yusukensanta/snowmock/commit/3d06896c43b47ac3a33b4b715c30836fa2bab26b))
* **sql:** UUIDV7() without a schema is Snowflake's function, also where you have a function of your own of that name, as on Snowflake; 0.23.0 called yours. A VALUES list takes no call of it (002014). Views and SQL functions that call it without a schema change too. my_db.my_schema.uuidv7() still calls yours, and so does the default of a column that a table has already ([#1565](https://github.com/yusukensanta/snowmock/issues/1565)) ([4b94272](https://github.com/yusukensanta/snowmock/commit/4b94272a39d61967ce12393c49388d38dc40e0cd))
* **storage:** a top-level column of a staged Parquet file with bytes of a fixed size of 16 (FIXED_LEN_BYTE_ARRAY) and no logical type is a BINARY also with BINARY_AS_TEXT = TRUE, the default, as on Snowflake. When all its bytes were UTF-8 text, 0.23.0 gave that text; now a VARCHAR column gets hexadecimal, a BINARY column the bytes and not what their text says in hexadecimal, and a comparison in a query of the stage compares the hexadecimal text ([#1569](https://github.com/yusukensanta/snowmock/issues/1569)) ([08429ac](https://github.com/yusukensanta/snowmock/commit/08429ac22cb73ea9628fc5d841d8e8240d328059))


### Statements Refused Now

* **exec:** a table made by CREATE TABLE … AS SELECT of such a conditional has that length, so a later write of a longer string into it fails (100078) ([#1484](https://github.com/yusukensanta/snowmock/issues/1484)) ([91e1f17](https://github.com/yusukensanta/snowmock/commit/91e1f178f2944cba535d898766a25f94432a3a81))
* **exec:** a table made from it by CREATE TABLE … AS SELECT has that type, so a larger later write fails (100046) ([#1497](https://github.com/yusukensanta/snowmock/issues/1497)) ([02eb79e](https://github.com/yusukensanta/snowmock/commit/02eb79e6ba94dfa99e59f3155933ad2088116423))
* **exec:** an UNPIVOT of two such columns with different digits, such as GREATEST(1, 2) and GREATEST(1, 100), fails (001090) ([#1497](https://github.com/yusukensanta/snowmock/issues/1497)) ([02eb79e](https://github.com/yusukensanta/snowmock/commit/02eb79e6ba94dfa99e59f3155933ad2088116423))
* **exec:** UNPIVOT of such a column together with a NUMBER(18,0) column, such as a COUNT(*), fails with 001090, as on Snowflake ([#1518](https://github.com/yusukensanta/snowmock/issues/1518)) ([4b9f34e](https://github.com/yusukensanta/snowmock/commit/4b9f34e625cc748a778c4ea7caea2e7af31bcdc4))
* **server:** with more than 256 blocks, CALLs and EXECUTEs running at once, one more waits, so with STATEMENT_TIMEOUT_IN_SECONDS set it can fail with 000630 ([#1551](https://github.com/yusukensanta/snowmock/issues/1551)) ([f04c9c4](https://github.com/yusukensanta/snowmock/commit/f04c9c4c0e7327a952ec8ac7af7c51fc8d292498))
* **service:** `CREATE TASK` or `ALTER TASK … SET FINALIZE` with a root that is no task (091471), that has a predecessor or is a finalizer (091497), or that is the task itself (091466) ([#1500](https://github.com/yusukensanta/snowmock/issues/1500)) ([e9d83cd](https://github.com/yusukensanta/snowmock/commit/e9d83cd20e597a26299966b6e5a0a97057bfb405))
* **service:** a CREATE TASK or ALTER TASK that gives a finalizer a predecessor (091468), a follower (091469) or a schedule (091470), as Snowflake refuses it. Tasks stored this way still open, show and drop ([#1516](https://github.com/yusukensanta/snowmock/issues/1516)) ([64bab09](https://github.com/yusukensanta/snowmock/commit/64bab094fc6230cec6397aab6d90ca856bf66bbc))
* **service:** a scalar function whose body reads a table, called with $n, fails with 002031, or SNOWMOCK-0001 where the body has an aggregate; it answered with a column of the body's table ([#1528](https://github.com/yusukensanta/snowmock/issues/1528)) ([3852380](https://github.com/yusukensanta/snowmock/commit/3852380e0f836115f0fd1ba41f67a12e41938ace))
* **service:** a second finalizer of one root (091472), and `ALTER TASK … SET FINALIZE` of a task that has a finalizer (091788) ([#1500](https://github.com/yusukensanta/snowmock/issues/1500)) ([e9d83cd](https://github.com/yusukensanta/snowmock/commit/e9d83cd20e597a26299966b6e5a0a97057bfb405))
* **service:** ALLOW_OVERLAPPING_EXECUTION = TRUE on a task with a predecessor or on a finalizer is 091434, also when GET_DDL text of such a task is run again ([#1540](https://github.com/yusukensanta/snowmock/issues/1540)) ([a863252](https://github.com/yusukensanta/snowmock/commit/a863252c3b455606935a6955fdcecc47fc3b9ad3))
* **service:** CREATE FUNCTION with RETURNS UUID and a body that gives another type fails with 090207, and with a UUID column in RETURNS TABLE with 090210, as on Snowflake; 0.23.0 did not look at the type. Functions that are stored already work as before, but their own GET_DDL text is refused when it is run again ([#1554](https://github.com/yusukensanta/snowmock/issues/1554)) ([a40c01e](https://github.com/yusukensanta/snowmock/commit/a40c01e52787bfbc8fc7a6b061520bf4dfd9bfd7))
* **service:** CREATE OR REPLACE of a task that has a finalizer by a finalizer or a task with a predecessor (091498), and ALTER TASK ADD AFTER of such a task (091856) ([#1516](https://github.com/yusukensanta/snowmock/issues/1516)) ([64bab09](https://github.com/yusukensanta/snowmock/commit/64bab094fc6230cec6397aab6d90ca856bf66bbc))
* **service:** CREATE TABLE with a UUID as the default of a VARCHAR column, such as b VARCHAR DEFAULT 'a'::UUID, fails with 002262, as on Snowflake; add ::VARCHAR to it. A table that 0.23.0 made stays. An INSERT that needs the default failed there; it still fails when the text is no UUID, and works now when it is one ([#1565](https://github.com/yusukensanta/snowmock/issues/1565)) ([4b94272](https://github.com/yusukensanta/snowmock/commit/4b94272a39d61967ce12393c49388d38dc40e0cd))
* **service:** CREATE TASK and ALTER TASK SET with a SCHEDULE that is not valid are 091086, 091440, 091851, 091404, 091087 or 001008. A task that is already stored stays; GET_DDL text of it can be refused when run again ([#1540](https://github.com/yusukensanta/snowmock/issues/1540)) ([a863252](https://github.com/yusukensanta/snowmock/commit/a863252c3b455606935a6955fdcecc47fc3b9ad3))
* **sql:** a CONNECT BY condition that is as a whole a NOT, a BETWEEN, IS NULL, a CASE, IFF, NVL, EQUAL_NULL or BOOLOR over PRIOR is 001108 as on Snowflake, also at CREATE VIEW; before, several returned rows. A view stored with one opens and lists, and fails with 001108 when read ([#1555](https://github.com/yusukensanta/snowmock/issues/1555)) ([fe86ae8](https://github.com/yusukensanta/snowmock/commit/fe86ae859da8cd1db68d605876e975f0729e3248))
* **sql:** a LAG or LEAD offset or an NTH_VALUE position that is computed, such as GREATEST(1, 2) or CAST(2 AS INT), now fails with 001015 ([#1525](https://github.com/yusukensanta/snowmock/issues/1525)) ([5834753](https://github.com/yusukensanta/snowmock/commit/5834753ec2508bdb60775ed72e769b21a4b8eeb7))
* **sql:** a number in ROLLUP, CUBE or GROUPING SETS that names no SELECT item or an aggregate (000979), or a window function (002063), where it was read as a constant ([#1533](https://github.com/yusukensanta/snowmock/issues/1533)) ([3f4dac2](https://github.com/yusukensanta/snowmock/commit/3f4dac2533cb3dce513204316874ed6e3c3c9bbe))
* **sql:** a property of CREATE STREAM before ON, and behind the source anything but AT, BEFORE and properties, such as COPY GRANTS, a tag or other words, is 001003 ([#1557](https://github.com/yusukensanta/snowmock/issues/1557)) ([938092c](https://github.com/yusukensanta/snowmock/commit/938092c50896afafd76ad8ca4a4bab966f06ff88))
* **sql:** a SQL function called with $n over a table function, an INFORMATION_SCHEMA view, RESULT_SCAN or a staged file, whose body reads that argument beside a FROM of its own, is 002031, or SNOWMOCK-0001 for a body with an aggregate; before, it returned a value from the body's table ([#1547](https://github.com/yusukensanta/snowmock/issues/1547)) ([45d98ef](https://github.com/yusukensanta/snowmock/commit/45d98ef0dbd73701773f64c5e189af4fcfc19af6))
* **sql:** a tag of CREATE TASK anywhere but directly behind the name is 001003 ([#1542](https://github.com/yusukensanta/snowmock/issues/1542)) ([83b3858](https://github.com/yusukensanta/snowmock/commit/83b3858e1db4e27ae9c2af1513ff1ba5eae93b58))
* **sql:** a tag value in ALTER ... SET TAG that is no string is 001008 for a number and 391805 for a word or NULL ([#1534](https://github.com/yusukensanta/snowmock/issues/1534)) ([3e7db6f](https://github.com/yusukensanta/snowmock/commit/3e7db6f91a2fb7f576724420c91ac0e7e429634c))
* **sql:** ALTER of an object with a first word that begins no action of any type, as in ALTER STAGE s REFERSH or ALTER WAREHOUSE w FOO = 1, or with no action at all (001003). It succeeded and changed nothing ([#1496](https://github.com/yusukensanta/snowmock/issues/1496)) ([f3999a9](https://github.com/yusukensanta/snowmock/commit/f3999a9e0d0d2494511b0d906043aaea74bd6bbb))
* **sql:** ALTER TAG, ALTER MASKING POLICY and ALTER ROW ACCESS POLICY with an action that the type doesn't have, as in ALTER TAG t FOO, or with a clause behind SET BODY -&gt; ... (001003), with an unknown property, as in ALTER TAG t SET FOO = 1 (001420), CREATE or ALTER TAG with MULTI_VALUE = FALSE (391930), and ALTER TAG with a bind for a value of ALLOWED_VALUES (SNOWMOCK-0001). They succeeded and changed nothing ([#1490](https://github.com/yusukensanta/snowmock/issues/1490)) ([6198d2a](https://github.com/yusukensanta/snowmock/commit/6198d2aa439ae1627ff2fbdb7cae5fc6a28661cc))
* **sql:** an invalid value behind WITH of CREATE WAREHOUSE, such as an unknown size, fails as it does without WITH, for example 001421 ([#1482](https://github.com/yusukensanta/snowmock/issues/1482)) ([cb7e3b4](https://github.com/yusukensanta/snowmock/commit/cb7e3b4e654c73496b0347c1225a2c5f1fedcc30))
* **sql:** an invalid value behind WITH TAG of a CREATE, such as an unknown warehouse size (001421) or a task's SCHEDULE (091086), fails as it does without the tag ([#1542](https://github.com/yusukensanta/snowmock/issues/1542)) ([83b3858](https://github.com/yusukensanta/snowmock/commit/83b3858e1db4e27ae9c2af1513ff1ba5eae93b58))
* **sql:** behind the source of CREATE STREAM a property written twice is 001424 and a number as the COMMENT is 001008 ([#1557](https://github.com/yusukensanta/snowmock/issues/1557)) ([938092c](https://github.com/yusukensanta/snowmock/commit/938092c50896afafd76ad8ca4a4bab966f06ff88))
* **sql:** CREATE FUNCTION with $n in its body is checked like any other: 090207 for a wrong type, 000904 for a column it doesn't have, also 090212, 002003 and 090203. No call of a function with $n could run before ([#1480](https://github.com/yusukensanta/snowmock/issues/1480)) ([904b0bc](https://github.com/yusukensanta/snowmock/commit/904b0bcaf314eecaf6e869f2662b326ba78c7cce))
* **sql:** CREATE MATERIALIZED VIEW, CREATE DYNAMIC TABLE and CREATE HYBRID TABLE that name one column twice, in their column list or in their query, fail with 002025, as on Snowflake ([#1492](https://github.com/yusukensanta/snowmock/issues/1492)) ([9f0c344](https://github.com/yusukensanta/snowmock/commit/9f0c3444d87c5df77123f569fb029a3857c67cba))
* **sql:** CREATE STREAM with another value than TRUE or FALSE for APPEND_ONLY, SHOW_INITIAL_ROWS or INSERT_ONLY, such as 'true' as a string or 1 (001008), or with punctuation in place of the value (001003) ([#1572](https://github.com/yusukensanta/snowmock/issues/1572)) ([b639817](https://github.com/yusukensanta/snowmock/commit/b639817a4b7ee52a61eb40b0f12a8be21fe9ab30))
* **sql:** CREATE TASK with a property, tag or COPY GRANTS behind AFTER or WHEN, or with AFTER behind them (001003), and one without a statement behind its predecessors (091076). Before, this text became the task's body: check the definition of tasks made this way ([#1524](https://github.com/yusukensanta/snowmock/issues/1524)) ([09489c1](https://github.com/yusukensanta/snowmock/commit/09489c1bdc4bdb0dd072f67533dd06aedfa25bd5))
* **sql:** CREATE VIEW … AS TABLE over a table that is not there now fails with 002003; it created a view that could not be read ([#1494](https://github.com/yusukensanta/snowmock/issues/1494)) ([9d2bbe0](https://github.com/yusukensanta/snowmock/commit/9d2bbe0fa987339109af974cb261bec0c45b8ee8))
* **sql:** CREATE VIEW of a query whose * over a CTE that is itself a * over another CTE (also through a subquery) repeats a column name fails with 002025, as on Snowflake. Views already stored still read ([#1529](https://github.com/yusukensanta/snowmock/issues/1529)) ([96b0478](https://github.com/yusukensanta/snowmock/commit/96b047841a46150cff477a3b252e94bfabbfe087))
* **sql:** CREATE VIEW over a query such as SELECT *, a from a CTE that reads a table through another CTE, which gives two columns one name, is 002025 as on Snowflake. A view made so before still reads ([#1541](https://github.com/yusukensanta/snowmock/issues/1541)) ([b066eb2](https://github.com/yusukensanta/snowmock/commit/b066eb2445477db4a31bbce3b44b274b799234c9))
* **sql:** CREATE VIEW over a query that names an ambiguous column is 002028; such a view was made and could not be read ([#1495](https://github.com/yusukensanta/snowmock/issues/1495)) ([3cbdb93](https://github.com/yusukensanta/snowmock/commit/3cbdb9373e2338caa7144744e3cff5cd6ff05aac))
* **sql:** CREATE VIEW over SELECT *, a from a set operation or from a query with a WITH of its own, which gives two columns one name, is 002025 as on Snowflake. A view made so before still reads ([#1567](https://github.com/yusukensanta/snowmock/issues/1567)) ([a8a9355](https://github.com/yusukensanta/snowmock/commit/a8a9355930b915b5a357def39522af8ec1d83d8d))
* **sql:** CREATE VIEW v AS SELECT NOT n FROM t over a number or a string is 002022 as on Snowflake, as an operator without a name is elsewhere; before, it made a view that could not be read. Such a view now reads ([#1543](https://github.com/yusukensanta/snowmock/issues/1543)) ([337a55e](https://github.com/yusukensanta/snowmock/commit/337a55e93c4e02ddf2ab1c6445b659e5bd751d32))
* **sql:** DECODE with NOT over a string that is no boolean word, such as DECODE(NOT s, FALSE, ...) where s holds 'abc', is 100037 as on Snowflake; before, it gave rows ([#1536](https://github.com/yusukensanta/snowmock/issues/1536)) ([23e3c3c](https://github.com/yusukensanta/snowmock/commit/23e3c3c38a24d221f8947b823bcb96d1c22a8c4a))
* **sql:** HAVING or QUALIFY by an alias that two items of the SELECT list have is 002028, as on Snowflake, unless a column of a source has the name; also in a view that is stored already, which then can't be read ([#1495](https://github.com/yusukensanta/snowmock/issues/1495)) ([3cbdb93](https://github.com/yusukensanta/snowmock/commit/3cbdb9373e2338caa7144744e3cff5cd6ff05aac))
* **sql:** LIMIT, OFFSET and FETCH with a computed number, brackets or a plus sign, such as GREATEST(1, 2), CAST(2 AS INT), (2) or +2, now fail with 001003 ([#1525](https://github.com/yusukensanta/snowmock/issues/1525)) ([5834753](https://github.com/yusukensanta/snowmock/commit/5834753ec2508bdb60775ed72e769b21a4b8eeb7))
* **sql:** words that mean nothing behind CREATE NETWORK RULE, PASSWORD POLICY, SESSION POLICY or IMAGE REPOSITORY, or behind SUSPEND, RESUME or REFRESH of a materialized view, compute pool, service or external table, are 001003 ([#1508](https://github.com/yusukensanta/snowmock/issues/1508)) ([4a0dd5f](https://github.com/yusukensanta/snowmock/commit/4a0dd5fc5c4774697f925a4a41ed29d7c12dd416))
* **sql:** words that mean nothing behind CREATE STAGE, CREATE FILE FORMAT, or SUSPEND, RESUME, REFRESH of a warehouse, task, alert, dynamic table, pipe or stage are 001003 ([#1482](https://github.com/yusukensanta/snowmock/issues/1482)) ([cb7e3b4](https://github.com/yusukensanta/snowmock/commit/cb7e3b4e654c73496b0347c1225a2c5f1fedcc30))
* **sql:** words that mean nothing behind the properties of CREATE SECRET, and a comma behind its TAG list, are 001003, also with IF NOT EXISTS ([#1559](https://github.com/yusukensanta/snowmock/issues/1559)) ([3d06896](https://github.com/yusukensanta/snowmock/commit/3d06896c43b47ac3a33b4b715c30836fa2bab26b))
* **sql:** words that mean nothing in ALTER ... UNSET or SET TAG, an UNSET without a property, a comma at its end, and SET TAG without &lt;tag&gt; = &lt;value&gt; are 001003 ([#1534](https://github.com/yusukensanta/snowmock/issues/1534)) ([3e7db6f](https://github.com/yusukensanta/snowmock/commit/3e7db6f91a2fb7f576724420c91ac0e7e429634c))
* **storage:** such a column is no number, date, time or boolean, as on Snowflake: a COPY into a column of these types, and a cast or arithmetic in a query of the stage ($1:id::NUMBER, $1:id + 1), fail with 100071. 0.23.0 read its text, or with BINARY_AS_TEXT = FALSE a COPY read its hexadecimal digits as a number. It is also too long for a VARCHAR of less than 32 characters (100074) and a BINARY of less than 16 bytes (100145), and PARSE_JSON of it fails (100069) ([#1569](https://github.com/yusukensanta/snowmock/issues/1569)) ([08429ac](https://github.com/yusukensanta/snowmock/commit/08429ac22cb73ea9628fc5d841d8e8240d328059))

## [0.23.0](https://github.com/yusukensanta/snowmock/compare/v0.22.0...v0.23.0) (2026-12-30)


### Features

* **exec:** ANY and ALL of a subquery over two VARIANTs ([#1425](https://github.com/yusukensanta/snowmock/issues/1425)) ([e31e77b](https://github.com/yusukensanta/snowmock/commit/e31e77b9d00b93816a9af7ded134587da0664328))
* **exec:** GET_PATH with a path that isn't constant ([#1430](https://github.com/yusukensanta/snowmock/issues/1430)) ([7a47062](https://github.com/yusukensanta/snowmock/commit/7a47062414e2da1e1b58f64214dec50df67371dc))
* **exec:** NTH_VALUE and moving MIN and MAX of a VARIANT ([#1415](https://github.com/yusukensanta/snowmock/issues/1415)) ([e20dd95](https://github.com/yusukensanta/snowmock/commit/e20dd95cad7cfcef58bade25d9cb7c53839785bc))
* **exec:** SYSTEM$WAIT waits, and a cancel or timeout ends it ([#1388](https://github.com/yusukensanta/snowmock/issues/1388)) ([bc02035](https://github.com/yusukensanta/snowmock/commit/bc020351b3bfdf3889ae56abedde0c6df0de2f9e))
* **exec:** the rest of the BITMAP functions ([#1414](https://github.com/yusukensanta/snowmock/issues/1414)) ([829b2d9](https://github.com/yusukensanta/snowmock/commit/829b2d9c973c4778ea8ee2249dfc324782e11804))
* **service:** a request of several statements runs them one by one ([#1398](https://github.com/yusukensanta/snowmock/issues/1398)) ([02a8c21](https://github.com/yusukensanta/snowmock/commit/02a8c21b6bc79720e586aa9cb4b587e6a3ea374d))
* **service:** ALTER of a tag's allowed values and of a policy's body ([#1420](https://github.com/yusukensanta/snowmock/issues/1420)) ([ad9a51e](https://github.com/yusukensanta/snowmock/commit/ad9a51e0b87db6c1e7dc212271e828ef323fe703))
* **service:** EXPLAIN CREATE TABLE ([#1477](https://github.com/yusukensanta/snowmock/issues/1477)) ([2f37777](https://github.com/yusukensanta/snowmock/commit/2f37777280ecaeb71e7c99938e69cb86527d087b))
* **service:** GET_DDL and DESCRIBE of masking and row access policies ([#1410](https://github.com/yusukensanta/snowmock/issues/1410)) ([707c6f0](https://github.com/yusukensanta/snowmock/commit/707c6f0cbe956443c17c67c959deb50d0f060ada))
* **service:** GET_DDL of a schema with tags and policies ([#1416](https://github.com/yusukensanta/snowmock/issues/1416)) ([264dbdf](https://github.com/yusukensanta/snowmock/commit/264dbdf660d399938892b5689cae3aeddb583f9a))
* **service:** GET_DDL of tags ([#1407](https://github.com/yusukensanta/snowmock/issues/1407)) ([a73b818](https://github.com/yusukensanta/snowmock/commit/a73b81878d88602a6a9f20dcb9f70830140bf342))
* **service:** INFER_SCHEMA takes FILES, IGNORE_CASE and the two counts ([#1453](https://github.com/yusukensanta/snowmock/issues/1453)) ([cd6cdde](https://github.com/yusukensanta/snowmock/commit/cd6cddea3dd7b131b57748437575a8c80f5a350d))
* **sql:** quarters and commas in a RANGE frame's interval ([#1419](https://github.com/yusukensanta/snowmock/issues/1419)) ([de66a71](https://github.com/yusukensanta/snowmock/commit/de66a71fad18fa126484920b1e8f9c7344a7b3e3))
* **sql:** the pipe operator -&gt;&gt; ([#1440](https://github.com/yusukensanta/snowmock/issues/1440)) ([f05a677](https://github.com/yusukensanta/snowmock/commit/f05a67785e1a46e2a4ba2284668464c11fd51636))


### Bug Fixes

* **catalog:** the text of a view escapes its comment as Snowflake does ([#1457](https://github.com/yusukensanta/snowmock/issues/1457)) ([3a0e8db](https://github.com/yusukensanta/snowmock/commit/3a0e8dbf45f807115d5e0bce03894553febb3284))
* **exec:** a BOOLEAN compares with a number, as on Snowflake ([#1402](https://github.com/yusukensanta/snowmock/issues/1402)) ([26137e6](https://github.com/yusukensanta/snowmock/commit/26137e6713bc7be679379bef6173a1dbfc55e92c))
* **exec:** a CASE of texts, numbers and booleans, and dates beside numbers, as on Snowflake ([#1468](https://github.com/yusukensanta/snowmock/issues/1468)) ([14c4211](https://github.com/yusukensanta/snowmock/commit/14c4211ff6a3f4a5feb7c645a4348eb607567b64))
* **exec:** a RANGE interval of hours over a DATE keeps its hours ([#1479](https://github.com/yusukensanta/snowmock/issues/1479)) ([303a709](https://github.com/yusukensanta/snowmock/commit/303a709c6fa798537082e638df2f0c9d3e4dbf24))
* **exec:** a recursive step of fewer decimal places takes the anchor's ([#1432](https://github.com/yusukensanta/snowmock/issues/1432)) ([6179ff6](https://github.com/yusukensanta/snowmock/commit/6179ff6f841f4a22049a93812f83304b033dfb8a))
* **exec:** ALL over a correlated aggregate compares with its one row ([#1471](https://github.com/yusukensanta/snowmock/issues/1471)) ([7cc942e](https://github.com/yusukensanta/snowmock/commit/7cc942e68a3586c8a14bc078da043d01d0aea881))
* **exec:** casts of numbers, booleans and times to TIMESTAMP_TZ answer as on Snowflake ([#1422](https://github.com/yusukensanta/snowmock/issues/1422)) ([afa3f56](https://github.com/yusukensanta/snowmock/commit/afa3f56eff53b7d9c33a8b7198a4ed7053ca984c))
* **exec:** CREATE TABLE AS SELECT of a bit function over a computed constant ([#1445](https://github.com/yusukensanta/snowmock/issues/1445)) ([4c72dae](https://github.com/yusukensanta/snowmock/commit/4c72daeed64bcd3d3eced8388865f383d1abf97e))
* **exec:** LAG and LEAD with a TIMESTAMP_TZ default over another type ([#1429](https://github.com/yusukensanta/snowmock/issues/1429)) ([e36008c](https://github.com/yusukensanta/snowmock/commit/e36008c23f0540fe67ac8f6b42fb6a766bbee6f6))
* **exec:** LOWER of a letter that grows goes into a column of its own length ([#1441](https://github.com/yusukensanta/snowmock/issues/1441)) ([ac24e25](https://github.com/yusukensanta/snowmock/commit/ac24e253c31b3ddeb72fc3ac374841128668be4d))
* **exec:** NOT over = ANY or IN of a subquery keeps unknown rows ([#1455](https://github.com/yusukensanta/snowmock/issues/1455)) ([551ef41](https://github.com/yusukensanta/snowmock/commit/551ef4151193a8cb111ee4afafa727334e7906c0))
* **exec:** QUALIFY filters by a column beside a window of the select list ([#1408](https://github.com/yusukensanta/snowmock/issues/1408)) ([71f7ac9](https://github.com/yusukensanta/snowmock/commit/71f7ac9f290160bbc7c5184d88043b89f63c299b))
* **exec:** TRY_CAST of a date, time or timestamp is refused ([#1467](https://github.com/yusukensanta/snowmock/issues/1467)) ([6099d77](https://github.com/yusukensanta/snowmock/commit/6099d7766daba806bd3d737ce119b8a2ee95b2f7))
* **server:** file statements and blocks have Snowflake's statementTypeId ([#1452](https://github.com/yusukensanta/snowmock/issues/1452)) ([c77b41e](https://github.com/yusukensanta/snowmock/commit/c77b41e1e0c047d02d2ec7111aab1d411417a43e))
* **server:** LIST has the statementTypeId of a SHOW, as recorded ([#1399](https://github.com/yusukensanta/snowmock/issues/1399)) ([32e7e22](https://github.com/yusukensanta/snowmock/commit/32e7e22a08f077a31b2373e86a20a74bbdd8e62a))
* **service:** a database-level future grant that a schema hides warns ([#1395](https://github.com/yusukensanta/snowmock/issues/1395)) ([c794cca](https://github.com/yusukensanta/snowmock/commit/c794cca116778016d062e58e73a89d941a7c1973))
* **service:** a finalizer of a root in another schema is 091479 ([#1393](https://github.com/yusukensanta/snowmock/issues/1393)) ([cb1a972](https://github.com/yusukensanta/snowmock/commit/cb1a9728dc15ff32d079652785bf82b45946d63a))
* **service:** a NULL_IF string in parentheses is one string ([#1444](https://github.com/yusukensanta/snowmock/issues/1444)) ([dd52935](https://github.com/yusukensanta/snowmock/commit/dd52935aa3134c5c7a0fb5202d2b1e8296cd20cb))
* **service:** array binds in a query are 002049, too few staged values are 100080 ([#1396](https://github.com/yusukensanta/snowmock/issues/1396)) ([4c5a572](https://github.com/yusukensanta/snowmock/commit/4c5a57203a7c5b50b50a5c956f2dfd2ad35558f2))
* **service:** mask secrets wherever they stand in a statement about an object ([#1436](https://github.com/yusukensanta/snowmock/issues/1436)) ([fe4d8af](https://github.com/yusukensanta/snowmock/commit/fe4d8af59a32c48ce9fbf832810eb5068deae46f))
* **service:** mask the value of a secret header ([#1466](https://github.com/yusukensanta/snowmock/issues/1466)) ([1762f93](https://github.com/yusukensanta/snowmock/commit/1762f938b0407c6d9eb0ef3b4c163c4f9351282b))
* **service:** REAL and BINARY binds are typed as on Snowflake ([#1394](https://github.com/yusukensanta/snowmock/issues/1394)) ([7c57a76](https://github.com/yusukensanta/snowmock/commit/7c57a76f2ad45771bb616a1e582db16d8f97b0e2))
* **service:** the ownership of future tables in a schema can be granted ([#1405](https://github.com/yusukensanta/snowmock/issues/1405)) ([5210fe4](https://github.com/yusukensanta/snowmock/commit/5210fe42f8eba995fb3175e96cb2ddb638683204))
* **service:** the rest of ALTER COLUMN answers as Snowflake does ([#1434](https://github.com/yusukensanta/snowmock/issues/1434)) ([3445f9b](https://github.com/yusukensanta/snowmock/commit/3445f9b811bb67044ed17d40e7f1d8db34000066))
* **sql:** a * beside a repeated name over several sources with a table ([#1474](https://github.com/yusukensanta/snowmock/issues/1474)) ([4ffd262](https://github.com/yusukensanta/snowmock/commit/4ffd2621578fde41a17278ededf9131c1b0d8422))
* **sql:** a refused CLONE clause is named whole ([#1443](https://github.com/yusukensanta/snowmock/issues/1443)) ([83613fa](https://github.com/yusukensanta/snowmock/commit/83613fa8d5127441fbc49a08a64fc5db863ed510)), closes [#1403](https://github.com/yusukensanta/snowmock/issues/1403)
* **sql:** a string literal has the characters of its \x, \u and octal escapes ([#1451](https://github.com/yusukensanta/snowmock/issues/1451)) ([d0c7e57](https://github.com/yusukensanta/snowmock/commit/d0c7e571dc06d0c03ba08352b1b5f64b9c76ce7c))
* **sql:** a written column list can't name a column "$1" ([#1411](https://github.com/yusukensanta/snowmock/issues/1411)) ([ccf502a](https://github.com/yusukensanta/snowmock/commit/ccf502a22d3b3329d7dc47b0d4d2b59af770c9cc))
* **sql:** CREATE of a function or procedure takes no COLLATE on an argument ([#1465](https://github.com/yusukensanta/snowmock/issues/1465)) ([417043c](https://github.com/yusukensanta/snowmock/commit/417043c9451ac773810e0433ff15706fbe0a8c36))
* **sql:** CREATE of a tag, stream or policy refuses a property that it doesn't have ([#1478](https://github.com/yusukensanta/snowmock/issues/1478)) ([d988f2a](https://github.com/yusukensanta/snowmock/commit/d988f2af86fdfdbd61dbb14c79fa7c181b635a4b))
* **sql:** CREATE TABLE can't name a column twice ([#1431](https://github.com/yusukensanta/snowmock/issues/1431)) ([4255610](https://github.com/yusukensanta/snowmock/commit/4255610803aa8915edb610e3d5e40cdf93a37cd5))
* **sql:** VALUES without parentheses can follow a comma in FROM ([#1472](https://github.com/yusukensanta/snowmock/issues/1472)) ([a62a412](https://github.com/yusukensanta/snowmock/commit/a62a412067115bd3cc199e507f952468830289a3))


### Performance Improvements

* **exec:** a column of text is not copied to be cast to a number ([#1470](https://github.com/yusukensanta/snowmock/issues/1470)) ([53e486a](https://github.com/yusukensanta/snowmock/commit/53e486ab43491ef30e33e729c1f9deb99f69dba0))
* **server:** a login reads the metadata store off the async workers ([#1421](https://github.com/yusukensanta/snowmock/issues/1421)) ([96a0d5f](https://github.com/yusukensanta/snowmock/commit/96a0d5f0467b454c4df1f848a17c4c91a0054990)), closes [#1301](https://github.com/yusukensanta/snowmock/issues/1301)
* **server:** a statement that changes rows waits on a thread of its own ([#1446](https://github.com/yusukensanta/snowmock/issues/1446)) ([0b4af52](https://github.com/yusukensanta/snowmock/commit/0b4af526259e1e4adefb99110c47ff456b844311))
* **sql:** a string of doubled quotes is read once ([#1475](https://github.com/yusukensanta/snowmock/issues/1475)) ([633885a](https://github.com/yusukensanta/snowmock/commit/633885a13fc58fdddb6c88ec7d106730742ba7a7))
* **sql:** a value joined with || is read once when secrets are masked ([#1433](https://github.com/yusukensanta/snowmock/issues/1433)) ([13086b3](https://github.com/yusukensanta/snowmock/commit/13086b31ddad91b5daed8a258092406920fe2a0d))
* **sql:** the checks that cannot concern a statement do not read its tokens ([#1454](https://github.com/yusukensanta/snowmock/issues/1454)) ([edb9301](https://github.com/yusukensanta/snowmock/commit/edb93015b5b970b63699588be0a8a9378d73f387))


### Security

* **service:** v0.22.0 and earlier kept some passwords, secrets and tokens in clear in metadata.sqlite3 in the data directory, and DESCRIBE showed them: those in the list of a property, as in CREATE CATALOG INTEGRATION with REST_AUTHENTICATION = (... OAUTH_CLIENT_SECRET or BEARER_TOKEN), those behind a mistyped word or without an equals sign, as in CREATE USER u PASSWORD '...', and the second string of a value put together with ||. This version masks them. If you gave a real one to an older version, replace it: copies and backups of the directory still hold it ([#1436](https://github.com/yusukensanta/snowmock/issues/1436)) ([fe4d8af](https://github.com/yusukensanta/snowmock/commit/fe4d8af59a32c48ce9fbf832810eb5068deae46f))
* **service:** v0.22.0 and earlier kept the value of a header such as Authorization or x-api-key in clear in metadata.sqlite3 in the data directory, and DESCRIBE showed it: those in WEBHOOK_HEADERS of a notification integration and in HEADERS of an external function. This version masks them. A secret in WEBHOOK_URL or WEBHOOK_BODY_TEMPLATE of a notification integration, or in the text of a task or a procedure that makes such an integration or function, is not masked: do not put a real one there. If you gave a real one to an older version, replace it: copies and backups of the directory still hold it ([#1466](https://github.com/yusukensanta/snowmock/issues/1466)) ([1762f93](https://github.com/yusukensanta/snowmock/commit/1762f938b0407c6d9eb0ef3b4c163c4f9351282b))


### Deletes Data

* **service:** when it opens a data directory, this version replaces such passwords, secrets and tokens in the stored definitions and properties of objects with '********'. An older version can still open the directory ([#1436](https://github.com/yusukensanta/snowmock/issues/1436)) ([fe4d8af](https://github.com/yusukensanta/snowmock/commit/fe4d8af59a32c48ce9fbf832810eb5068deae46f))
* **service:** when it opens a data directory, this version replaces the values of such headers with '********'. An older version can still open the directory ([#1466](https://github.com/yusukensanta/snowmock/issues/1466)) ([1762f93](https://github.com/yusukensanta/snowmock/commit/1762f938b0407c6d9eb0ef3b4c163c4f9351282b))


### Changed Answers

* **catalog:** the `text` of `SHOW VIEWS` (and `query` of `SHOW AS RESOURCE VIEWS`) writes line breaks, tabs, `"`, control characters and non-ASCII characters of a view's comment as escapes such as `\n` and `\u00E9`, and quotes a reserved word a view was renamed to ([#1457](https://github.com/yusukensanta/snowmock/issues/1457)) ([3a0e8db](https://github.com/yusukensanta/snowmock/commit/3a0e8dbf45f807115d5e0bce03894553febb3284))
* **exec:** a NUMBER cast to TIMESTAMP_TZ has the number's scale and not 9 where a statement gave no value: SYSTEM$TYPEOF, the type of an empty result and the column of a CREATE TABLE AS SELECT over no rows ([#1422](https://github.com/yusukensanta/snowmock/issues/1422)) ([afa3f56](https://github.com/yusukensanta/snowmock/commit/afa3f56eff53b7d9c33a8b7198a4ed7053ca984c))
* **exec:** a RANGE window frame with an interval of hours, minutes or seconds over a DATE order key now counts them, with the date as its midnight, as on Snowflake, where only the whole days counted ([#1479](https://github.com/yusukensanta/snowmock/issues/1479)) ([303a709](https://github.com/yusukensanta/snowmock/commit/303a709c6fa798537082e638df2f0c9d3e4dbf24))
* **exec:** NOT (NULL = ANY (SELECT …)) over a subquery that gives no rows now matches no row, as on Snowflake, where it matched every row ([#1455](https://github.com/yusukensanta/snowmock/issues/1455)) ([551ef41](https://github.com/yusukensanta/snowmock/commit/551ef4151193a8cb111ee4afafa727334e7906c0))
* **exec:** NOT (x IN (SELECT …)) and NOT (x op ANY (SELECT …)) in a WHERE, HAVING or QUALIFY now keep the rows whose comparison is unknown (a NULL x, or a NULL in the subquery), as Snowflake does, so SELECT returns more rows and DELETE and UPDATE change more rows ([#1455](https://github.com/yusukensanta/snowmock/issues/1455)) ([551ef41](https://github.com/yusukensanta/snowmock/commit/551ef4151193a8cb111ee4afafa727334e7906c0))
* **exec:** x op ALL (SELECT MAX, MIN, SUM, AVG or COUNT_IF … that reads the outer row, without GROUP BY) is now unknown for an outer row that matches no rows, as on Snowflake, where it was true, so SELECT returns fewer rows and DELETE and UPDATE change fewer rows ([#1471](https://github.com/yusukensanta/snowmock/issues/1471)) ([7cc942e](https://github.com/yusukensanta/snowmock/commit/7cc942e68a3586c8a14bc078da043d01d0aea881))
* **server:** `REMOVE` has the `statementTypeId` 0 (was 28932), so `cursor.rowcount` of the Python connector 5.x is -1 after it (was the number of files removed) ([#1452](https://github.com/yusukensanta/snowmock/issues/1452)) ([c77b41e](https://github.com/yusukensanta/snowmock/commit/c77b41e1e0c047d02d2ec7111aab1d411417a43e))
* **server:** a block of Snowflake Scripting has the `statementTypeId` 36864 (was 4096) ([#1452](https://github.com/yusukensanta/snowmock/issues/1452)) ([c77b41e](https://github.com/yusukensanta/snowmock/commit/c77b41e1e0c047d02d2ec7111aab1d411417a43e))
* **server:** the answer to a `PUT` and to a `GET` that transfers files has no `statementTypeId` (was 28930 and 28929) ([#1452](https://github.com/yusukensanta/snowmock/issues/1452)) ([c77b41e](https://github.com/yusukensanta/snowmock/commit/c77b41e1e0c047d02d2ec7111aab1d411417a43e))
* **service:** `NULL_IF = '(x)'` in a file format replaces the string `(x)`, as on Snowflake; before, a load replaced `x` ([#1444](https://github.com/yusukensanta/snowmock/issues/1444)) ([dd52935](https://github.com/yusukensanta/snowmock/commit/dd52935aa3134c5c7a0fb5202d2b1e8296cd20cb))
* **service:** a BINARY bind is BINARY(n) for its n bytes, in SYSTEM$TYPEOF, error messages and the column that CREATE TABLE ... AS SELECT ? makes ([#1394](https://github.com/yusukensanta/snowmock/issues/1394)) ([7c57a76](https://github.com/yusukensanta/snowmock/commit/7c57a76f2ad45771bb616a1e582db16d8f97b0e2))
* **service:** a named file format with a list of bare words, `NULL_IF = (x, y)`, which Snowflake refuses, no longer replaces `x` or `y`; write the strings in quotes ([#1444](https://github.com/yusukensanta/snowmock/issues/1444)) ([dd52935](https://github.com/yusukensanta/snowmock/commit/dd52935aa3134c5c7a0fb5202d2b1e8296cd20cb))
* **service:** a REAL bind inserted into a VARIANT, OBJECT or ARRAY column is a FLOAT: TYPEOF of the VARIANT is DOUBLE (was DECIMAL or INTEGER), and the value reads as 1.500000000000000e+00 (was 1.5) ([#1394](https://github.com/yusukensanta/snowmock/issues/1394)) ([7c57a76](https://github.com/yusukensanta/snowmock/commit/7c57a76f2ad45771bb616a1e582db16d8f97b0e2))
* **service:** a Snowpark read with `PATTERN` and no schema (Parquet, CSV, JSON with `INFER_SCHEMA`) gives the columns of the files that match, where it could give one column (`$1` or `C1`) or the columns of other files too ([#1453](https://github.com/yusukensanta/snowmock/issues/1453)) ([cd6cdde](https://github.com/yusukensanta/snowmock/commit/cd6cddea3dd7b131b57748437575a8c80f5a350d))
* **service:** ALTER MASKING POLICY and ALTER ROW ACCESS POLICY with SET BODY change the body that DESCRIBE shows. They succeeded and changed nothing. For a policy that an older version made they still don't, until it is created again ([#1420](https://github.com/yusukensanta/snowmock/issues/1420)) ([ad9a51e](https://github.com/yusukensanta/snowmock/commit/ad9a51e0b87db6c1e7dc212271e828ef323fe703))
* **service:** DESCRIBE MASKING POLICY and DESCRIBE ROW ACCESS POLICY give one row with name, signature, return_type and body, as Snowflake does, and no longer a list of properties. A policy that an older version made is still listed the old way until it is created again ([#1410](https://github.com/yusukensanta/snowmock/issues/1410)) ([707c6f0](https://github.com/yusukensanta/snowmock/commit/707c6f0cbe956443c17c67c959deb50d0f060ada))
* **service:** GRANT ... ON FUTURE ... IN DATABASE adds a warning to its status when a schema has its own future grant for the type ([#1395](https://github.com/yusukensanta/snowmock/issues/1395)) ([c794cca](https://github.com/yusukensanta/snowmock/commit/c794cca116778016d062e58e73a89d941a7c1973))
* **service:** SHOW FUTURE GRANTS sorts its rows by type, name, grantee and privilege, not in the order granted ([#1405](https://github.com/yusukensanta/snowmock/issues/1405)) ([5210fe4](https://github.com/yusukensanta/snowmock/commit/5210fe42f8eba995fb3175e96cb2ddb638683204))
* **sql:** '\x41', '\101' and '\u00e9' in a statement give the character, not the digits, and '\a' and '\Z' the letter; also in views and SQL functions that are stored already. Data, defaults, comments and format options stored before keep what they have ([#1451](https://github.com/yusukensanta/snowmock/issues/1451)) ([d0c7e57](https://github.com/yusukensanta/snowmock/commit/d0c7e571dc06d0c03ba08352b1b5f64b9c76ce7c))
* **sql:** a -&gt;&gt; that was ignored now runs what follows it and answers with that, after CREATE of most objects but tables, schemas, databases, sequences, tasks and alerts (stages, file formats, views, policies, warehouses, roles, users and others) and after ALTER ... SUSPEND, RESUME, REFRESH and some other ALTERs ([#1440](https://github.com/yusukensanta/snowmock/issues/1440)) ([f05a677](https://github.com/yusukensanta/snowmock/commit/f05a67785e1a46e2a4ba2284668464c11fd51636))
* **sql:** SHOW MASKING POLICIES and SHOW ROW ACCESS POLICIES show the comment that CREATE has behind the body. It was empty. A policy that an older version made keeps the empty comment until it is created again or gets one with ALTER ([#1410](https://github.com/yusukensanta/snowmock/issues/1410)) ([707c6f0](https://github.com/yusukensanta/snowmock/commit/707c6f0cbe956443c17c67c959deb50d0f060ada))
* **sql:** SHOW TAGS shows the comment of a tag created with ALLOWED_VALUES followed by COMMENT. It was empty. A tag that an older version made keeps the empty comment until it is created again or gets one with ALTER TAG ([#1407](https://github.com/yusukensanta/snowmock/issues/1407)) ([a73b818](https://github.com/yusukensanta/snowmock/commit/a73b81878d88602a6a9f20dcb9f70830140bf342))


### Statements Refused Now

* **exec:** a BOOLEAN, TIME or FLOAT cast to TIMESTAMP_TZ (001007) and TRY_CAST of a NUMBER to it (001065) fail when the statement is compiled, also where no row was read, as in a view stored with such a cast ([#1422](https://github.com/yusukensanta/snowmock/issues/1422)) ([afa3f56](https://github.com/yusukensanta/snowmock/commit/afa3f56eff53b7d9c33a8b7198a4ed7053ca984c))
* **exec:** a date, time or timestamp beside a number or a boolean in CASE, IFF, DECODE, NVL, IFNULL, NVL2, GREATEST, LEAST, NULLIF or as the default of LAG or LEAD is 001038, also in a view ([#1468](https://github.com/yusukensanta/snowmock/issues/1468)) ([14c4211](https://github.com/yusukensanta/snowmock/commit/14c4211ff6a3f4a5feb7c645a4348eb607567b64))
* **exec:** CREATE FUNCTION with RETURNS TIMESTAMP_TZ and a number cast to it as the body fails with 090207, or 090210 for a table function ([#1422](https://github.com/yusukensanta/snowmock/issues/1422)) ([afa3f56](https://github.com/yusukensanta/snowmock/commit/afa3f56eff53b7d9c33a8b7198a4ed7053ca984c))
* **exec:** TRY_CAST of a DATE, a TIME or a timestamp, except a DATE to DATE (001065, or 001007 for a target such as NUMBER). Use CAST. A view or SQL function that has one fails when it is read or called ([#1467](https://github.com/yusukensanta/snowmock/issues/1467)) ([6099d77](https://github.com/yusukensanta/snowmock/commit/6099d7766daba806bd3d737ce119b8a2ee95b2f7))
* **exec:** UNION, INTERSECT, EXCEPT or MINUS with a column that is a date, time or timestamp in one branch and a number or a boolean in another is 001790, also in a view ([#1468](https://github.com/yusukensanta/snowmock/issues/1468)) ([14c4211](https://github.com/yusukensanta/snowmock/commit/14c4211ff6a3f4a5feb7c645a4348eb607567b64))
* **server:** while 256 UPDATE, DELETE, MERGE or INSERT OVERWRITE statements run or wait, one more waits too, also for another table, and can reach its statement timeout there (000630) ([#1446](https://github.com/yusukensanta/snowmock/issues/1446)) ([0b4af52](https://github.com/yusukensanta/snowmock/commit/0b4af526259e1e4adefb99110c47ff456b844311))
* **service:** a CREATE VIEW or CREATE PROCEDURE with a malformed value behind a key such as PASSWORD in front of its AS, as in CREATE VIEW v PASSWORD = 1abc AS SELECT 1 (002022) or CREATE PROCEDURE p() RETURNS INT PASSWORD = [@abc](https://github.com/abc) AS SELECT 1 (001003). The rest of such a statement was kept without being read ([#1436](https://github.com/yusukensanta/snowmock/issues/1436)) ([fe4d8af](https://github.com/yusukensanta/snowmock/commit/fe4d8af59a32c48ce9fbf832810eb5068deae46f))
* **service:** a request whose num_statements (MULTI_STATEMENT_COUNT) is not the number of its statements fails with 000008, also with one statement. Send the right number, or 0 ([#1398](https://github.com/yusukensanta/snowmock/issues/1398)) ([02a8c21](https://github.com/yusukensanta/snowmock/commit/02a8c21b6bc79720e586aa9cb4b587e6a3ea374d))
* **service:** CREATE TABLE ... AS SELECT ? with a BINARY bind makes a BINARY(n) column, so a longer value inserted later fails with 100145. Write the column type out, or cast the bind (?::BINARY(8388608)). Tables made before keep their type ([#1394](https://github.com/yusukensanta/snowmock/issues/1394)) ([7c57a76](https://github.com/yusukensanta/snowmock/commit/7c57a76f2ad45771bb616a1e582db16d8f97b0e2))
* **service:** CREATE TASK and ALTER TASK … SET FINALIZE with a root in another schema are 091479, as on Snowflake; a finalizer already stored that way stays ([#1393](https://github.com/yusukensanta/snowmock/issues/1393)) ([cb1a972](https://github.com/yusukensanta/snowmock/commit/cb1a9728dc15ff32d079652785bf82b45946d63a))
* **sql:** a string with a cut-short escape, such as 'C:\users' or '\x4', is 001830, 001831, 001834 or 001835, as on Snowflake; a stored SQL procedure with one in its body now fails when called. Write the backslash twice ([#1451](https://github.com/yusukensanta/snowmock/issues/1451)) ([d0c7e57](https://github.com/yusukensanta/snowmock/commit/d0c7e571dc06d0c03ba08352b1b5f64b9c76ce7c))
* **sql:** a table or view column named $ with digits alone, such as "$1", in a written column list or ADD COLUMN is 002044, as on Snowflake ([#1411](https://github.com/yusukensanta/snowmock/issues/1411)) ([ccf502a](https://github.com/yusukensanta/snowmock/commit/ccf502a22d3b3329d7dc47b0d4d2b59af770c9cc))
* **sql:** CREATE FUNCTION, PROCEDURE and EXTERNAL FUNCTION with a COLLATE on an argument are 001003, as on Snowflake; such a routine could not be called before. A stored one stays, and its GET_DDL text is refused when run again ([#1465](https://github.com/yusukensanta/snowmock/issues/1465)) ([417043c](https://github.com/yusukensanta/snowmock/commit/417043c9451ac773810e0433ff15706fbe0a8c36))
* **sql:** CREATE TABLE with one column name twice in its list, such as (a INT, A TEXT), is 002025, as on Snowflake; also with IF NOT EXISTS over a table that exists. A table already stored so still loads ([#1431](https://github.com/yusukensanta/snowmock/issues/1431)) ([4255610](https://github.com/yusukensanta/snowmock/commit/4255610803aa8915edb610e3d5e40cdf93a37cd5))
* **sql:** CREATE TAG, CREATE STREAM, CREATE MASKING POLICY and CREATE ROW ACCESS POLICY with a property that the type doesn't have, as in CREATE STREAM s ON TABLE t FOO = 1 (001420, as on Snowflake). It was kept and had no effect. An object that an older version made with one stays ([#1478](https://github.com/yusukensanta/snowmock/issues/1478)) ([d988f2a](https://github.com/yusukensanta/snowmock/commit/d988f2af86fdfdbd61dbb14c79fa7c181b635a4b))
* **sql:** CREATE VIEW ... AS SELECT *, a FROM r, s, where one column name comes twice, is 002025, as on Snowflake; a view stored so still reads, and fails with 002057 once a column is added to a source ([#1474](https://github.com/yusukensanta/snowmock/issues/1474)) ([4ffd262](https://github.com/yusukensanta/snowmock/commit/4ffd2621578fde41a17278ededf9131c1b0d8422))

## [0.22.0](https://github.com/yusukensanta/snowmock/compare/v0.21.0...v0.22.0) (2026-12-30)


### Features

* **exec:** COLLATION is NULL, as nothing here has a collation ([#1333](https://github.com/yusukensanta/snowmock/issues/1333)) ([1ed3cb9](https://github.com/yusukensanta/snowmock/commit/1ed3cb9abb77ded4886fe31ebf5be0df8a950717))
* **exec:** TO_CHAR writes a NUMBER in hexadecimal ([#1341](https://github.com/yusukensanta/snowmock/issues/1341)) ([6d6642b](https://github.com/yusukensanta/snowmock/commit/6d6642bc45bbf682c81ace47a820156b53039232))
* **server:** functions and procedures over the REST API ([#1214](https://github.com/yusukensanta/snowmock/issues/1214)) ([#1326](https://github.com/yusukensanta/snowmock/issues/1326)) ([413a938](https://github.com/yusukensanta/snowmock/commit/413a93842fb141afb7db398a2edd10e031a0d672))
* **server:** stages over the REST API ([#1214](https://github.com/yusukensanta/snowmock/issues/1214)) ([#1318](https://github.com/yusukensanta/snowmock/issues/1318)) ([b5df3e6](https://github.com/yusukensanta/snowmock/commit/b5df3e6fdf51757d15f0bfc3f8f0ac57bd0b9870))
* **server:** suspend, resume and use a warehouse over the REST API ([#1214](https://github.com/yusukensanta/snowmock/issues/1214)) ([#1322](https://github.com/yusukensanta/snowmock/issues/1322)) ([1ff5444](https://github.com/yusukensanta/snowmock/commit/1ff54449bc7e51ca4c20db596ba562fd0898c256))
* **server:** tasks over the REST API ([#1214](https://github.com/yusukensanta/snowmock/issues/1214)) ([#1323](https://github.com/yusukensanta/snowmock/issues/1323)) ([b04b62f](https://github.com/yusukensanta/snowmock/commit/b04b62fc4054bed605c9524c4dbe7fae109b5585))
* **server:** views over the REST API ([#1214](https://github.com/yusukensanta/snowmock/issues/1214)) ([#1316](https://github.com/yusukensanta/snowmock/issues/1316)) ([d8b4495](https://github.com/yusukensanta/snowmock/commit/d8b4495b942bf7384055d4e23347aac6f3da7717))
* **server:** warehouses over the REST API ([#1321](https://github.com/yusukensanta/snowmock/issues/1321)) ([fd6e44d](https://github.com/yusukensanta/snowmock/commit/fd6e44d66a02bec9b1cfd04c4e1e76c32aebea29))
* **service:** a stage's file format, options and directory table in the REST object ([#1317](https://github.com/yusukensanta/snowmock/issues/1317)) ([#1371](https://github.com/yusukensanta/snowmock/issues/1371)) ([34ef6fe](https://github.com/yusukensanta/snowmock/commit/34ef6fe8b8508a091f840dab5a098a41db6c11ea))
* **service:** GET_DDL writes a temporary file format ([#1351](https://github.com/yusukensanta/snowmock/issues/1351)) ([48907e0](https://github.com/yusukensanta/snowmock/commit/48907e0d5cbb309e04a821b43ef1e2111cbcc1ef))


### Bug Fixes

* **catalog:** clippy passes on a package that leaves test-util off ([#1357](https://github.com/yusukensanta/snowmock/issues/1357)) ([96d2154](https://github.com/yusukensanta/snowmock/commit/96d21542b8c33391010dc24d9dddf64a1536560c))
* **exec:** a negative length in LPAD and SPACE, and LENGTH(NULL) as a number, no longer panic ([#1292](https://github.com/yusukensanta/snowmock/issues/1292)) ([6a206f0](https://github.com/yusukensanta/snowmock/commit/6a206f00d5d6556459162c706ea074fc4b1172ac))
* **exec:** ARRAY_COMPACT, ARRAY_CAT and ARRAY_TO_STRING refuse what is no array ([#1348](https://github.com/yusukensanta/snowmock/issues/1348)) ([6eb32b3](https://github.com/yusukensanta/snowmock/commit/6eb32b32b5663dd6c7a1ef6cf88b47ac056ea130))
* **exec:** ARRAY_INTERSECTION orders its values as Snowflake does ([#1334](https://github.com/yusukensanta/snowmock/issues/1334)) ([3d544a0](https://github.com/yusukensanta/snowmock/commit/3d544a0d991a64f4fbe47f20b3f3cc4e2fbd28c0))
* **exec:** ARRAYS_TO_OBJECT refuses a key that comes twice ([#1376](https://github.com/yusukensanta/snowmock/issues/1376)) ([a3022a1](https://github.com/yusukensanta/snowmock/commit/a3022a1bd254a7fd3b6d3568122a26a3bb3ac334))
* **exec:** ARRAYS_TO_OBJECT refuses what Snowflake refuses ([#1370](https://github.com/yusukensanta/snowmock/issues/1370)) ([0d11316](https://github.com/yusukensanta/snowmock/commit/0d113168335836b25d95aba42a848afeaa7eca79))
* **exec:** FLATTEN RECURSIVE of a scalar gives one row ([#1330](https://github.com/yusukensanta/snowmock/issues/1330)) ([a56f279](https://github.com/yusukensanta/snowmock/commit/a56f2794eba027f38e8162f837ddbf56057abf5a))
* **exec:** PERCENTILE_CONT of a FLOAT keeps every digit between two values ([#1293](https://github.com/yusukensanta/snowmock/issues/1293)) ([1da0352](https://github.com/yusukensanta/snowmock/commit/1da03527ef08096180b112c6a57fae8f6728a0ca))
* **exec:** SKEW and KURTOSIS of whole numbers take the mean as Snowflake rounds it ([#1340](https://github.com/yusukensanta/snowmock/issues/1340)) ([4d87e9a](https://github.com/yusukensanta/snowmock/commit/4d87e9a91fafd4c380818eb50ee68d708cf79938))
* **exec:** SYSTEM$TYPEOF says the storage of a date, time or timestamp ([#1383](https://github.com/yusukensanta/snowmock/issues/1383)) ([2c6e019](https://github.com/yusukensanta/snowmock/commit/2c6e019f4c96195d76dff14d7346ca1b45d24b9c))
* **exec:** text functions and LIKE take a number ([#1315](https://github.com/yusukensanta/snowmock/issues/1315)) ([73d6c40](https://github.com/yusukensanta/snowmock/commit/73d6c40d926144cdec1ff3183b7c95e2d03e03d3))
* **scripts:** the recording takes the passphrase of an encrypted key from the environment ([#1346](https://github.com/yusukensanta/snowmock/issues/1346)) ([e7b2147](https://github.com/yusukensanta/snowmock/commit/e7b2147ef4325c8f75d7c46f1c4832f50235b348))
* **server:** a request sent again without the retry mark runs its statement once ([#1377](https://github.com/yusukensanta/snowmock/issues/1377)) ([e17756b](https://github.com/yusukensanta/snowmock/commit/e17756b30d246eb16c7d1004dadcb3b2a5df31f7))
* **server:** a slow statement is answered with 333334, as on Snowflake ([#1382](https://github.com/yusukensanta/snowmock/issues/1382)) ([c776c50](https://github.com/yusukensanta/snowmock/commit/c776c50fa45ff4ebfba484af03cab19cfb5905a7))
* **server:** a task's predecessors are of the schema in the path ([#1214](https://github.com/yusukensanta/snowmock/issues/1214)) ([#1324](https://github.com/yusukensanta/snowmock/issues/1324)) ([719c423](https://github.com/yusukensanta/snowmock/commit/719c42366c03fad39d518f78c731e0a3f9fe0dc6))
* **server:** every driver is told AUTOCOMMIT, so a with block keeps no open BEGIN ([#1369](https://github.com/yusukensanta/snowmock/issues/1369)) ([bc03912](https://github.com/yusukensanta/snowmock/commit/bc039126924a35fc5819c3e16fc39104435dc8d2))
* **server:** statementTypeId of ALTER ROLE RENAME and DROP ROLE as recorded ([#1391](https://github.com/yusukensanta/snowmock/issues/1391)) ([bca6649](https://github.com/yusukensanta/snowmock/commit/bca6649b06ca7fa688ae19f42bb798203ca6605d))
* **service:** a clone keeps the root of a qualified finalizer ([#1347](https://github.com/yusukensanta/snowmock/issues/1347)) ([ad06186](https://github.com/yusukensanta/snowmock/commit/ad061861a7a685105be991f9ade925a5df631fc0))
* **service:** binds typed VARIANT, OBJECT or ARRAY are 002040, a NULL OBJECT or ARRAY is taken ([#1361](https://github.com/yusukensanta/snowmock/issues/1361)) ([#1381](https://github.com/yusukensanta/snowmock/issues/1381)) ([7dbd9a7](https://github.com/yusukensanta/snowmock/commit/7dbd9a74973ebd585280fcfbd5cff0656ee53ce7))
* **service:** CREATE STAGE says Stage area, an unknown PUT option is 001006 ([#1379](https://github.com/yusukensanta/snowmock/issues/1379)) ([c92fba6](https://github.com/yusukensanta/snowmock/commit/c92fba63bf557ae45e9dcb98c5e169b402218bd5))
* **service:** DESCRIBE STAGE lists a stage's options as Snowflake does ([#1336](https://github.com/yusukensanta/snowmock/issues/1336)) ([de510b7](https://github.com/yusukensanta/snowmock/commit/de510b7380ccb150c7940e943d587b46fa38a9d7))
* **service:** REVOKE of a grant that was granted on, and DROP ROLE of a grantor ([#1385](https://github.com/yusukensanta/snowmock/issues/1385)) ([e07cdda](https://github.com/yusukensanta/snowmock/commit/e07cdda63ab48508335d0f0996bc442985397dd6))
* **service:** SHOW STAGES has Snowflake's columns ([#1349](https://github.com/yusukensanta/snowmock/issues/1349)) ([a7ea046](https://github.com/yusukensanta/snowmock/commit/a7ea0463e992000898242c0fbc854b301b4107ff))
* **service:** SHOW TASKS names finalizers and their roots in task_relations ([#1390](https://github.com/yusukensanta/snowmock/issues/1390)) ([5f62e6b](https://github.com/yusukensanta/snowmock/commit/5f62e6b607bceef58a5ac45920691521c9971de4))
* **service:** USE SECONDARY ROLES takes a list, and ALL leaves out the primary role ([#1392](https://github.com/yusukensanta/snowmock/issues/1392)) ([9af6062](https://github.com/yusukensanta/snowmock/commit/9af606296f2ded3e1b64eb584f214f117ba37d01))
* **sql:** $n over a USING or NATURAL join counts the columns of * ([#1353](https://github.com/yusukensanta/snowmock/issues/1353)) ([5a607d5](https://github.com/yusukensanta/snowmock/commit/5a607d566966d8d36fb4be1174bfb63f99182d8f))
* **sql:** $n over an outer USING join counts the NULL side's keys ([#1372](https://github.com/yusukensanta/snowmock/issues/1372)) ([e944e87](https://github.com/yusukensanta/snowmock/commit/e944e87570c163be3e7a84edb5a2559db639f873))
* **sql:** a context function needs its parentheses ([#1374](https://github.com/yusukensanta/snowmock/issues/1374)) ([c767298](https://github.com/yusukensanta/snowmock/commit/c767298e0cfe7ab5b3ccfead28e77af80f066a75))
* **sql:** a list of options nests 50 levels deep at most ([#1345](https://github.com/yusukensanta/snowmock/issues/1345)) ([393f0ed](https://github.com/yusukensanta/snowmock/commit/393f0ed7c93800844bf4b9132f74c2f964ff4f0c))
* **sql:** a quoted "$n" takes the column's place ([#1337](https://github.com/yusukensanta/snowmock/issues/1337)) ([9398d8d](https://github.com/yusukensanta/snowmock/commit/9398d8de8c47676af9af7342c0d3ad4524c5e90b))
* **sql:** a row count above 2^62 - 1 is refused ([#1331](https://github.com/yusukensanta/snowmock/issues/1331)) ([f23bd8f](https://github.com/yusukensanta/snowmock/commit/f23bd8f049ac4f26736f278e1491e6b86945e518))
* **sql:** a sampled GENERATOR can be counted ([#1355](https://github.com/yusukensanta/snowmock/issues/1355)) ([97b0107](https://github.com/yusukensanta/snowmock/commit/97b01071be7e3786d4412f35baafcb452de1ce18))
* **sql:** CREATE SCHEMA … CLONE refuses a property written twice ([#1384](https://github.com/yusukensanta/snowmock/issues/1384)) ([4e02361](https://github.com/yusukensanta/snowmock/commit/4e023614687ab4883649664b42da0c0a44892b7c))
* **sql:** repeated clauses of CREATE SCHEMA and DESC TABLE are read in one pass ([#1375](https://github.com/yusukensanta/snowmock/issues/1375)) ([615fc99](https://github.com/yusukensanta/snowmock/commit/615fc9958aa7e4f7a2312d97ab1ccd6761785991))


### Changed Answers

* **exec:** a FLATTEN with RECURSIVE =&gt; TRUE of a scalar VARIANT, or with a PATH that leads to a scalar, now gives one row where it gave none (with OUTER =&gt; TRUE, where it gave a row of NULLs), so row counts over such columns can rise ([#1330](https://github.com/yusukensanta/snowmock/issues/1330)) ([a56f279](https://github.com/yusukensanta/snowmock/commit/a56f2794eba027f38e8162f837ddbf56057abf5a))
* **exec:** ARRAY_CAT and ARRAY_TO_STRING with a SQL NULL argument give NULL also when the other argument is no array ([#1348](https://github.com/yusukensanta/snowmock/issues/1348)) ([6eb32b3](https://github.com/yusukensanta/snowmock/commit/6eb32b32b5663dd6c7a1ef6cf88b47ac056ea130))
* **exec:** ARRAY_INTERSECTION no longer sorts its values: they come in the order of the longer array, or of the second when both are as long, with SQL NULLs last ([#1334](https://github.com/yusukensanta/snowmock/issues/1334)) ([3d544a0](https://github.com/yusukensanta/snowmock/commit/3d544a0d991a64f4fbe47f20b3f3cc4e2fbd28c0))
* **exec:** in a statement with a text function or LIKE on such a column, CASE, IFF, COALESCE, NVL, GREATEST and LEAST of the column and a text give a NUMBER, as on Snowflake, where v0.21.0 gave a text: 1.00000 as NUMBER(18,5) beside a text that isn't a number and is never chosen, 1 beside '9'; an INSERT of it into a text column stores 1.00000 where it stored 1 ([#1315](https://github.com/yusukensanta/snowmock/issues/1315)) ([73d6c40](https://github.com/yusukensanta/snowmock/commit/73d6c40d926144cdec1ff3183b7c95e2d03e03d3))
* **exec:** over a column of numbers and texts from a set operation, a text function or LIKE no longer makes IFF, CASE, COALESCE and the like give the number with five places: 1 where it was 1.00000, as on Snowflake ([#1315](https://github.com/yusukensanta/snowmock/issues/1315)) ([73d6c40](https://github.com/yusukensanta/snowmock/commit/73d6c40d926144cdec1ff3183b7c95e2d03e03d3))
* **exec:** PERCENTILE_CONT of a FLOAT that falls between two values is exact to about 16 digits, where it was exact to a millionth of their distance ([#1293](https://github.com/yusukensanta/snowmock/issues/1293)) ([1da0352](https://github.com/yusukensanta/snowmock/commit/1da03527ef08096180b112c6a57fae8f6728a0ca))
* **exec:** SKEW and KURTOSIS of whole numbers give other values, from the fifth digit on for a few whole numbers, and further apart in a window ([#1340](https://github.com/yusukensanta/snowmock/issues/1340)) ([4d87e9a](https://github.com/yusukensanta/snowmock/commit/4d87e9a91fafd4c380818eb50ee68d708cf79938))
* **exec:** SYSTEM$TYPEOF of a date, time or timestamp ends in [SB4], [SB8] or [SB16], as in DATE[SB4]; SPLIT_PART(SYSTEM$TYPEOF(x), '[', 1) gives the type alone ([#1383](https://github.com/yusukensanta/snowmock/issues/1383)) ([2c6e019](https://github.com/yusukensanta/snowmock/commit/2c6e019f4c96195d76dff14d7346ca1b45d24b9c))
* **server:** `GET /api/v2/warehouses` applies `like`, `startsWith`, `showLimit` and `fromName`, which it ignored ([#1321](https://github.com/yusukensanta/snowmock/issues/1321)) ([fd6e44d](https://github.com/yusukensanta/snowmock/commit/fd6e44d66a02bec9b1cfd04c4e1e76c32aebea29))
* **server:** `GET /api/v2/warehouses` gives each warehouse with its properties, not its name alone, and a name that is no plain identifier comes in quotes ([#1321](https://github.com/yusukensanta/snowmock/issues/1321)) ([fd6e44d](https://github.com/yusukensanta/snowmock/commit/fd6e44d66a02bec9b1cfd04c4e1e76c32aebea29))
* **server:** a query request sent again with the same requestId, statement and binds no longer runs the statement again, also without retryCount or retry: it gets the first answer ([#1377](https://github.com/yusukensanta/snowmock/issues/1377)) ([e17756b](https://github.com/yusukensanta/snowmock/commit/e17756b30d246eb16c7d1004dadcb3b2a5df31f7))
* **server:** a statement that still runs after 45 seconds is answered with the code 333334, not 333333. The drivers follow both; a client of your own that asks for results must take 333334 ([#1382](https://github.com/yusukensanta/snowmock/issues/1382)) ([c776c50](https://github.com/yusukensanta/snowmock/commit/c776c50fa45ff4ebfba484af03cab19cfb5905a7))
* **server:** GET /api/v2/databases/{database}/schemas/{schema}/stages gives the name of a stage that needs quotes with its quotes; v0.21.0 gave it without ([#1318](https://github.com/yusukensanta/snowmock/issues/1318)) ([b5df3e6](https://github.com/yusukensanta/snowmock/commit/b5df3e6fdf51757d15f0bfc3f8f0ac57bd0b9870))
* **server:** GET /api/v2/databases/{database}/schemas/{schema}/stages lists only what like, startsWith, showLimit and fromName ask for; v0.21.0 ignored them and listed every stage ([#1318](https://github.com/yusukensanta/snowmock/issues/1318)) ([b5df3e6](https://github.com/yusukensanta/snowmock/commit/b5df3e6fdf51757d15f0bfc3f8f0ac57bd0b9870))
* **server:** GET /api/v2/databases/{database}/schemas/{schema}/views lists only what like, startsWith, showLimit and fromName ask for; v0.21.0 ignored them and listed every view ([#1316](https://github.com/yusukensanta/snowmock/issues/1316)) ([d8b4495](https://github.com/yusukensanta/snowmock/commit/d8b4495b942bf7384055d4e23347aac6f3da7717))
* **server:** with autocommit on, a transaction that BEGIN left open in a with block of the Python connector is rolled back, not committed. Run COMMIT before the block ends ([#1369](https://github.com/yusukensanta/snowmock/issues/1369)) ([bc03912](https://github.com/yusukensanta/snowmock/commit/bc039126924a35fc5819c3e16fc39104435dc8d2))
* **service:** CREATE STAGE answers "Stage area S successfully created." where it said "Stage S successfully created." ([#1379](https://github.com/yusukensanta/snowmock/issues/1379)) ([c92fba6](https://github.com/yusukensanta/snowmock/commit/c92fba63bf557ae45e9dcb98c5e169b402218bd5))
* **service:** CURRENT_SECONDARY_ROLES() under ALL no longer lists the primary role ([#1392](https://github.com/yusukensanta/snowmock/issues/1392)) ([9af6062](https://github.com/yusukensanta/snowmock/commit/9af606296f2ded3e1b64eb584f214f117ba37d01))
* **service:** DESCRIBE STAGE gives Snowflake's columns parent_property, property, property_type, property_value and property_default, one row for each option of the stage, and no longer the rows property and value with its name, owner and comment ([#1336](https://github.com/yusukensanta/snowmock/issues/1336)) ([de510b7](https://github.com/yusukensanta/snowmock/commit/de510b7380ccb150c7940e943d587b46fa38a9d7))
* **service:** DROP ROLE and CREATE OR REPLACE ROLE remove the privileges that the role had granted on objects it owned or with a grant option ([#1385](https://github.com/yusukensanta/snowmock/issues/1385)) ([e07cdda](https://github.com/yusukensanta/snowmock/commit/e07cdda63ab48508335d0f0996bc442985397dd6))
* **service:** REVOKE ... CASCADE counts the dependent grants in "N objects affected" ([#1385](https://github.com/yusukensanta/snowmock/issues/1385)) ([e07cdda](https://github.com/yusukensanta/snowmock/commit/e07cdda63ab48508335d0f0996bc442985397dd6))
* **service:** SHOW STAGES has Snowflake's 17 columns, so owner, comment and owner_role_type are no longer the fifth to seventh; read them by name ([#1349](https://github.com/yusukensanta/snowmock/issues/1349)) ([a7ea046](https://github.com/yusukensanta/snowmock/commit/a7ea0463e992000898242c0fbc854b301b4107ff))
* **service:** SHOW TASKS and DESCRIBE TASK name a root's finalizer and a finalizer's root in task_relations, and a finalizer has no overlap_policy and "null" for allow_overlapping_execution, as on Snowflake ([#1390](https://github.com/yusukensanta/snowmock/issues/1390)) ([5f62e6b](https://github.com/yusukensanta/snowmock/commit/5f62e6b607bceef58a5ac45920691521c9971de4))
* **sql:** a quoted "$n" is the n-th column where none has that name, also before an alias: SELECT 5 AS "$1", "$1" + 1 FROM (SELECT 100 x) gives 101, not 6, and WHERE "$1" = 100 there gives a row, not none ([#1337](https://github.com/yusukensanta/snowmock/issues/1337)) ([9398d8d](https://github.com/yusukensanta/snowmock/commit/9398d8de8c47676af9af7342c0d3ad4524c5e90b))


### Statements Refused Now

* **exec:** ARRAY_COMPACT of a VARIANT that holds no array, and ARRAY_COMPACT, ARRAY_CAT and ARRAY_TO_STRING of a JSON null, fail with 100098; guard them with IS_ARRAY ([#1348](https://github.com/yusukensanta/snowmock/issues/1348)) ([6eb32b3](https://github.com/yusukensanta/snowmock/commit/6eb32b32b5663dd6c7a1ef6cf88b47ac056ea130))
* **exec:** ARRAYS_TO_OBJECT with a key that is no string, such as a number, a date or a JSON null, fails with 215002 ([#1370](https://github.com/yusukensanta/snowmock/issues/1370)) ([0d11316](https://github.com/yusukensanta/snowmock/commit/0d113168335836b25d95aba42a848afeaa7eca79))
* **exec:** ARRAYS_TO_OBJECT with key and value arrays of different lengths fails with 215001 ([#1370](https://github.com/yusukensanta/snowmock/issues/1370)) ([0d11316](https://github.com/yusukensanta/snowmock/commit/0d113168335836b25d95aba42a848afeaa7eca79))
* **exec:** ARRAYS_TO_OBJECT with the same key twice fails with 100103 ([#1376](https://github.com/yusukensanta/snowmock/issues/1376)) ([a3022a1](https://github.com/yusukensanta/snowmock/commit/a3022a1bd254a7fd3b6d3568122a26a3bb3ac334))
* **exec:** in a statement with a text function or LIKE on such a column, a text that isn't a number beside it (in CASE, IFF, DECODE, GREATEST or LEAST) fails with 100038, as on Snowflake: CASE WHEN x LIKE '1%' THEN x ELSE 'no' END ([#1315](https://github.com/yusukensanta/snowmock/issues/1315)) ([73d6c40](https://github.com/yusukensanta/snowmock/commit/73d6c40d926144cdec1ff3183b7c95e2d03e03d3))
* **exec:** PERCENTILE_CONT with a column as its percentile (001015), as on Snowflake ([#1293](https://github.com/yusukensanta/snowmock/issues/1293)) ([1da0352](https://github.com/yusukensanta/snowmock/commit/1da03527ef08096180b112c6a57fae8f6728a0ca))
* **server:** `GET /api/v2/warehouses` with `history=true` or a parameter it doesn't know (SNOWMOCK-0001), or with a `showLimit` that isn't a number above 0 (001003, 090037) or is over 10000 (090154), is answered with status 400; v0.21.0 ignored every parameter ([#1321](https://github.com/yusukensanta/snowmock/issues/1321)) ([fd6e44d](https://github.com/yusukensanta/snowmock/commit/fd6e44d66a02bec9b1cfd04c4e1e76c32aebea29))
* **server:** GET /api/v2/databases/{database}/schemas/{schema}/stages with history=true, deep=true, showLimit=0, a showLimit over 10000 or a query parameter snowmock doesn't know is answered with status 400; v0.21.0 ignored every parameter ([#1318](https://github.com/yusukensanta/snowmock/issues/1318)) ([b5df3e6](https://github.com/yusukensanta/snowmock/commit/b5df3e6fdf51757d15f0bfc3f8f0ac57bd0b9870))
* **server:** GET /api/v2/databases/{database}/schemas/{schema}/views with history=true, deep=true, showLimit=0, a showLimit over 10000 or a query parameter snowmock doesn't know is answered with status 400; v0.21.0 ignored every parameter ([#1316](https://github.com/yusukensanta/snowmock/issues/1316)) ([d8b4495](https://github.com/yusukensanta/snowmock/commit/d8b4495b942bf7384055d4e23347aac6f3da7717))
* **server:** such a request fails with SNOWMOCK-0005 when the first result is no longer kept (over 64 MiB, or old). Send a new requestId to run the statement again ([#1377](https://github.com/yusukensanta/snowmock/issues/1377)) ([e17756b](https://github.com/yusukensanta/snowmock/commit/e17756b30d246eb16c7d1004dadcb3b2a5df31f7))
* **service:** a query that reads "property" or "value" of DESCRIBE STAGE through RESULT_SCAN fails with 000904 ([#1336](https://github.com/yusukensanta/snowmock/issues/1336)) ([de510b7](https://github.com/yusukensanta/snowmock/commit/de510b7380ccb150c7940e943d587b46fa38a9d7))
* **sql:** `CURRENT_ROLE`, `CURRENT_DATABASE`, `CURRENT_SCHEMA`, `CURRENT_WAREHOUSE`, `CURRENT_ACCOUNT`, `CURRENT_VERSION`, `CURRENT_SESSION` and `CURRENT_SECONDARY_ROLES` without parentheses fail with 000904 in a SELECT without a table, in SET and in a DEFAULT of CREATE TABLE or of a procedure's argument; write `CURRENT_ROLE()` ([#1374](https://github.com/yusukensanta/snowmock/issues/1374)) ([c767298](https://github.com/yusukensanta/snowmock/commit/c767298e0cfe7ab5b3ccfead28e77af80f066a75))
* **sql:** a LIMIT, OFFSET, FETCH or TOP count above 4611686018427387903 (002010, or 002011 for an offset), also when bound or from a variable; a view, function, procedure or task that holds one fails when it is used ([#1331](https://github.com/yusukensanta/snowmock/issues/1331)) ([f23bd8f](https://github.com/yusukensanta/snowmock/commit/f23bd8f049ac4f26736f278e1491e6b86945e518))
* **sql:** a procedure that an older version created with a bare name such as `DEFAULT CURRENT_ROLE` on an argument fails with 000904 when it is called without that argument; create it again with `CURRENT_ROLE()` ([#1374](https://github.com/yusukensanta/snowmock/issues/1374)) ([c767298](https://github.com/yusukensanta/snowmock/commit/c767298e0cfe7ab5b3ccfead28e77af80f066a75))
* **sql:** a TYPE = clause of DESC TABLE or DESC VIEW right behind a semicolon is a syntax error, 001003, as on Snowflake ([#1375](https://github.com/yusukensanta/snowmock/issues/1375)) ([615fc99](https://github.com/yusukensanta/snowmock/commit/615fc9958aa7e4f7a2312d97ab1ccd6761785991))
* **sql:** CREATE SCHEMA … CLONE with COMMENT written twice in the same spelling is 001424, as on Snowflake ([#1384](https://github.com/yusukensanta/snowmock/issues/1384)) ([4e02361](https://github.com/yusukensanta/snowmock/commit/4e023614687ab4883649664b42da0c0a44892b7c))
* **sql:** CREATE SCHEMA with COMMENT or DATA_RETENTION_TIME_IN_DAYS written twice in the same spelling is 001424, as on Snowflake ([#1375](https://github.com/yusukensanta/snowmock/issues/1375)) ([615fc99](https://github.com/yusukensanta/snowmock/commit/615fc9958aa7e4f7a2312d97ab1ccd6761785991))
* **sql:** CREATE STAGE and ALTER STAGE with a FILE_FORMAT nested more than 50 levels deep fail with SNOWMOCK-0001 ([#1345](https://github.com/yusukensanta/snowmock/issues/1345)) ([393f0ed](https://github.com/yusukensanta/snowmock/commit/393f0ed7c93800844bf4b9132f74c2f964ff4f0c))
* **sql:** where an alias has the name of a quoted "$n", the column now wins: GROUP BY fails with 001104 and HAVING with 000979 when the column is not grouped, as on Snowflake, and QUALIFY over a window function's alias fails with SNOWMOCK-0001 ([#1337](https://github.com/yusukensanta/snowmock/issues/1337)) ([9398d8d](https://github.com/yusukensanta/snowmock/commit/9398d8de8c47676af9af7342c0d3ad4524c5e90b))

## [0.21.0](https://github.com/yusukensanta/snowmock/compare/v0.20.0...v0.21.0) (2026-12-29)


### Features

* **exec:** APPROX_PERCENTILE_ACCUMULATE, _COMBINE and _ESTIMATE ([#1216](https://github.com/yusukensanta/snowmock/issues/1216)) ([6438115](https://github.com/yusukensanta/snowmock/commit/64381157a6381a736db234bb520bbbfb336c9dfd)), closes [#1199](https://github.com/yusukensanta/snowmock/issues/1199)
* **exec:** BITMAP_CONSTRUCT_AGG, BITMAP_OR_AGG and BITMAP_COUNT ([#1224](https://github.com/yusukensanta/snowmock/issues/1224)) ([f00d2ba](https://github.com/yusukensanta/snowmock/commit/f00d2ba596f3f44eef05d269a2c722481bd0c606))
* **exec:** COMPRESS, DECOMPRESS_STRING and DECOMPRESS_BINARY ([#1263](https://github.com/yusukensanta/snowmock/issues/1263)) ([5a46f12](https://github.com/yusukensanta/snowmock/commit/5a46f123634cff0987860c39c046e277fa0f460d))
* **exec:** GETBIT, BITMAP_BUCKET_NUMBER, BITMAP_BIT_POSITION, REGR_VALX and REGR_VALY ([#1217](https://github.com/yusukensanta/snowmock/issues/1217)) ([d0fb345](https://github.com/yusukensanta/snowmock/commit/d0fb345465e5282e57aa7c13be82cbb37fc864d6))
* **exec:** HASH and HASH_AGG, with snowmock's own values ([#1248](https://github.com/yusukensanta/snowmock/issues/1248)) ([075162b](https://github.com/yusukensanta/snowmock/commit/075162b561390aaebb82ccf86e9a9c0d84b465c0))
* **exec:** SOUNDEX_P123 ([#1251](https://github.com/yusukensanta/snowmock/issues/1251)) ([38b36fd](https://github.com/yusukensanta/snowmock/commit/38b36fd4e5da59fec8a5f87699efc9f5414c339f))
* **exec:** TIME_SLICE takes a length that isn't a constant ([#1229](https://github.com/yusukensanta/snowmock/issues/1229)) ([b6db9c9](https://github.com/yusukensanta/snowmock/commit/b6db9c94ba343024aff0eeb1c6d5e0bbc2983937))
* **exec:** ZIPF, with Snowflake's values for a seed ([#1256](https://github.com/yusukensanta/snowmock/issues/1256)) ([91fbcdf](https://github.com/yusukensanta/snowmock/commit/91fbcdfa743a0824bf4cda7e9a5aa2ff51afc5a4))
* **server:** databases over the REST API ([#1214](https://github.com/yusukensanta/snowmock/issues/1214)) ([#1294](https://github.com/yusukensanta/snowmock/issues/1294)) ([0fc7aa5](https://github.com/yusukensanta/snowmock/commit/0fc7aa53747fbe98bbb96b80f491f7f7be1a9663))
* **server:** schemas over the REST API ([#1214](https://github.com/yusukensanta/snowmock/issues/1214)) ([#1308](https://github.com/yusukensanta/snowmock/issues/1308)) ([cf56617](https://github.com/yusukensanta/snowmock/commit/cf56617eb164efece49d174bae22db305cd02dcb))
* **server:** tables over the REST API ([#1214](https://github.com/yusukensanta/snowmock/issues/1214)) ([#1314](https://github.com/yusukensanta/snowmock/issues/1314)) ([20eba91](https://github.com/yusukensanta/snowmock/commit/20eba91401ff9a43948ac7c819965b69c6361247))
* **service:** a statement can be cancelled by an abort request ([#1245](https://github.com/yusukensanta/snowmock/issues/1245)) ([2d62b4d](https://github.com/yusukensanta/snowmock/commit/2d62b4df757fcb490dfb29afe0618d31956b19dd))
* **service:** GET_DDL writes file formats of every type ([#1205](https://github.com/yusukensanta/snowmock/issues/1205)) ([3fab959](https://github.com/yusukensanta/snowmock/commit/3fab95949b74a3e9dc518b820350a081d96da035))
* **service:** STATEMENT_TIMEOUT_IN_SECONDS ends a statement that runs past it ([#1258](https://github.com/yusukensanta/snowmock/issues/1258)) ([9a83092](https://github.com/yusukensanta/snowmock/commit/9a8309251d2eb5e4cf6595ed769d6b6fa2d8b1ce))
* **service:** SYSTEM$CANCEL_QUERY and SYSTEM$CANCEL_ALL_QUERIES cancel statements ([#1254](https://github.com/yusukensanta/snowmock/issues/1254)) ([103b11e](https://github.com/yusukensanta/snowmock/commit/103b11e4c96c7e7c828552c74594e5cd0b7157fb))
* **sql:** a statement can have several CONNECT BY hierarchies ([#1265](https://github.com/yusukensanta/snowmock/issues/1265)) ([bd6f08b](https://github.com/yusukensanta/snowmock/commit/bd6f08b8bd349c06a08ce9c6c87149462ef7888f))
* **sql:** CONNECT BY over a join ([#1270](https://github.com/yusukensanta/snowmock/issues/1270)) ([8b7f324](https://github.com/yusukensanta/snowmock/commit/8b7f3240e8356126bc6d68f2049bdd0a1216473b))
* **sql:** CONNECT BY runs more shapes, and ? binds keep their places ([#1262](https://github.com/yusukensanta/snowmock/issues/1262)) ([b688798](https://github.com/yusukensanta/snowmock/commit/b68879848077ebb57c055f79f7d5855500c8eabb))
* **sql:** DESCRIBE TABLE … TYPE = STAGE ([#1222](https://github.com/yusukensanta/snowmock/issues/1222)) ([5529370](https://github.com/yusukensanta/snowmock/commit/552937048cafb7ae7628a01558dee9f9b1cab456))
* **sql:** lambdas in the body of a function written in SQL ([#1240](https://github.com/yusukensanta/snowmock/issues/1240)) ([1b3b322](https://github.com/yusukensanta/snowmock/commit/1b3b322b999dc5d910110fc094d4d7192897cfd5))
* **sql:** name unaliased PIVOT values that are calls, date casts and CASE ([#1236](https://github.com/yusukensanta/snowmock/issues/1236)) ([fca8f13](https://github.com/yusukensanta/snowmock/commit/fca8f132a4f2fbf16f18999b2dfa129e16d6824d))


### Bug Fixes

* **catalog:** a multi-table INSERT and a CLONE of a database or schema are kept wholly or not at all ([#1289](https://github.com/yusukensanta/snowmock/issues/1289)) ([277f10e](https://github.com/yusukensanta/snowmock/commit/277f10e8da71c81dd3fc747433e52de938b89bb9)), closes [#1071](https://github.com/yusukensanta/snowmock/issues/1071)
* **deps:** update rust crate rusqlite to 0.44 ([#1137](https://github.com/yusukensanta/snowmock/issues/1137)) ([63a47b1](https://github.com/yusukensanta/snowmock/commit/63a47b1bf437b593f13272c75b7f0b2357e4ac52))
* **exec:** a correlated scalar subquery inside an aggregate or a GROUP BY key ([#1223](https://github.com/yusukensanta/snowmock/issues/1223)) ([b02c5da](https://github.com/yusukensanta/snowmock/commit/b02c5dabe3dd18608a24aec1765a9df881f5ee7c)), closes [#1076](https://github.com/yusukensanta/snowmock/issues/1076)
* **exec:** a difference of two timestamps is read as nothing else ([#1306](https://github.com/yusukensanta/snowmock/issues/1306)) ([8971cd1](https://github.com/yusukensanta/snowmock/commit/8971cd1e80f9eefe70f731c15c0d52d400829e0a))
* **exec:** a large COPY keeps the order of its file ([#1253](https://github.com/yusukensanta/snowmock/issues/1253)) ([35995a5](https://github.com/yusukensanta/snowmock/commit/35995a509e5635e32e17bd09ee3638c63aa45f79))
* **exec:** a large LIMIT takes no memory for the groups it names ([#1307](https://github.com/yusukensanta/snowmock/issues/1307)) ([9949f9e](https://github.com/yusukensanta/snowmock/commit/9949f9e4e4f334fa443ac56b8bf75cdd2c75c681))
* **exec:** a literal keeps its digits through subqueries in a set operation ([#1278](https://github.com/yusukensanta/snowmock/issues/1278)) ([dadb5ab](https://github.com/yusukensanta/snowmock/commit/dadb5ab0e782a294300299984c473339114e8b3f))
* **exec:** a RANGE of days and times takes timestamps of every year ([#1285](https://github.com/yusukensanta/snowmock/issues/1285)) ([c8c87d5](https://github.com/yusukensanta/snowmock/commit/c8c87d5191c889a3661a16de5e8467049d8eb8ec))
* **exec:** a RANGE window of intervals no longer ends in an internal error ([#1296](https://github.com/yusukensanta/snowmock/issues/1296)) ([9666416](https://github.com/yusukensanta/snowmock/commit/966641617a939bcf31d9f1aac1602284dd38d0d2))
* **exec:** a text compared with a number is compared exactly ([#1261](https://github.com/yusukensanta/snowmock/issues/1261)) ([aed207e](https://github.com/yusukensanta/snowmock/commit/aed207e38df210915876e8081ff0cbe64806b818))
* **exec:** a TRY_CAST of a zoned text in a LATERAL with DISTINCT ([#1286](https://github.com/yusukensanta/snowmock/issues/1286)) ([ce070d9](https://github.com/yusukensanta/snowmock/commit/ce070d93a8a1c398464f252c8b6a4ca1cec41544))
* **exec:** a VARIANT unloaded to Parquet is its text, not its JSON ([#1267](https://github.com/yusukensanta/snowmock/issues/1267)) ([8cb30d6](https://github.com/yusukensanta/snowmock/commit/8cb30d6587f49efc65381834a395cb94fb4a17e1))
* **exec:** ABS of -2^127 is out of range ([#1210](https://github.com/yusukensanta/snowmock/issues/1210)) ([ac0c707](https://github.com/yusukensanta/snowmock/commit/ac0c7070e7fdd644841ffd112a12c8b9f82191c0))
* **exec:** an outer set operation takes the type of the number column under it ([#1313](https://github.com/yusukensanta/snowmock/issues/1313)) ([91683b6](https://github.com/yusukensanta/snowmock/commit/91683b6f9b33439e2173e51f9b8e7fccf6b1932d))
* **exec:** arithmetic on a column of numbers and texts over a set operation ([#1219](https://github.com/yusukensanta/snowmock/issues/1219)) ([fea01ff](https://github.com/yusukensanta/snowmock/commit/fea01ff8847c587ae09bec34d2d5070944df7ec1)), closes [#1058](https://github.com/yusukensanta/snowmock/issues/1058)
* **exec:** binary values are stored as written under BASE64 output ([#1260](https://github.com/yusukensanta/snowmock/issues/1260)) ([da539e8](https://github.com/yusukensanta/snowmock/commit/da539e859287b4a05db1e04a03c81310055acb0a))
* **exec:** INSERT ALL numbers rows in the order of its source ([#1277](https://github.com/yusukensanta/snowmock/issues/1277)) ([125a3cb](https://github.com/yusukensanta/snowmock/commit/125a3cb5a6afe73b4a0f4eec95beb402e9cd2b69))
* **exec:** the refusal of a number as a timestamp names USE_LOGICAL_TYPE ([#1207](https://github.com/yusukensanta/snowmock/issues/1207)) ([f4af34d](https://github.com/yusukensanta/snowmock/commit/f4af34d202cd7a8c8696165bbe3eb2b26ba665c5))
* **exec:** type a column of numbers and texts before what reads it is planned ([#1233](https://github.com/yusukensanta/snowmock/issues/1233)) ([c5edbb3](https://github.com/yusukensanta/snowmock/commit/c5edbb3e4bb24ceff3e820ca14e3b51c6112f0af))
* **exec:** unary minus of -2^127 is out of range ([#1266](https://github.com/yusukensanta/snowmock/issues/1266)) ([1e7fd31](https://github.com/yusukensanta/snowmock/commit/1e7fd314a2ec88c4bf90b705bbf2c037eb6916d3))
* **server:** a request that is sent again does not run its statement again ([#1284](https://github.com/yusukensanta/snowmock/issues/1284)) ([3636b1e](https://github.com/yusukensanta/snowmock/commit/3636b1eacd27d310940b7d1464095c0348321a76))
* **server:** a statement that takes long is answered as in progress and asked for ([#1273](https://github.com/yusukensanta/snowmock/issues/1273)) ([a50f5b4](https://github.com/yusukensanta/snowmock/commit/a50f5b46aed20a1debff811c768026a48114b68e))
* **server:** an asynchronous statement is answered before it runs ([#1299](https://github.com/yusukensanta/snowmock/issues/1299)) ([e3e2e13](https://github.com/yusukensanta/snowmock/commit/e3e2e1391b9b8947464aa4a345741fd6a29da376))
* **service:** a COPY that fails takes no sequence or AUTOINCREMENT numbers ([#1244](https://github.com/yusukensanta/snowmock/issues/1244)) ([15093f0](https://github.com/yusukensanta/snowmock/commit/15093f0c38e0fbe3c37e9af38c9df433d7309126))
* **service:** a statement is counted as waiting for a turn once it is in line ([#1242](https://github.com/yusukensanta/snowmock/issues/1242)) ([5e1f063](https://github.com/yusukensanta/snowmock/commit/5e1f063683aac53993b751c2ea30f122c77ee403))
* **service:** a statement that waits takes none of the server's threads ([#1225](https://github.com/yusukensanta/snowmock/issues/1225)) ([4e375c8](https://github.com/yusukensanta/snowmock/commit/4e375c84e1449b75b0a7758b9c5a1877de09d2b0))
* **service:** dynamic, materialized and event tables share names with tables and views ([#1226](https://github.com/yusukensanta/snowmock/issues/1226)) ([d4526e0](https://github.com/yusukensanta/snowmock/commit/d4526e07519b9bd85713879a4fed3d1a252b923c))
* **service:** GET_DDL drops dead foreign keys and writes more defaults as Snowflake does ([#1211](https://github.com/yusukensanta/snowmock/issues/1211)) ([ea03ffa](https://github.com/yusukensanta/snowmock/commit/ea03ffa27b8d502d4d52c47d05328eaf813ec123))
* **service:** several changes of one column in one ALTER TABLE ([#1232](https://github.com/yusukensanta/snowmock/issues/1232)) ([bfb724c](https://github.com/yusukensanta/snowmock/commit/bfb724c30ce215a23ca31439fce41cfdc23bcc91))
* **sql:** a binary literal that isn't pairs of digits is refused ([#1279](https://github.com/yusukensanta/snowmock/issues/1279)) ([cf8bc07](https://github.com/yusukensanta/snowmock/commit/cf8bc07449c772171bc6ff795445a8c2f6845f66))
* **sql:** a NUMBER type with a precision or scale that there isn't is refused ([#1309](https://github.com/yusukensanta/snowmock/issues/1309)) ([dc76931](https://github.com/yusukensanta/snowmock/commit/dc769311735be30ee50e4ac274a11e35d06087a6))
* **sql:** a password or key in the text of a task or procedure is masked ([#1255](https://github.com/yusukensanta/snowmock/issues/1255)) ([3efcd74](https://github.com/yusukensanta/snowmock/commit/3efcd74511d26bd33fdb7f4f61b2c39f7bd783cb))
* **sql:** a UNION beside a recursive CTE keeps its ORDER BY, LIMIT and WITH ([#1209](https://github.com/yusukensanta/snowmock/issues/1209)) ([7d21c2b](https://github.com/yusukensanta/snowmock/commit/7d21c2b44d7bd35506ba7a910ed85613f7125111))
* **sql:** CONNECT BY over a join reads names as Snowflake does ([#1276](https://github.com/yusukensanta/snowmock/issues/1276)) ([d44761c](https://github.com/yusukensanta/snowmock/commit/d44761ce9321ffe21cf6c670dcfc083d1db32a7d))
* **sql:** CONNECT BY reads a SELECT item's name as Snowflake does ([#1282](https://github.com/yusukensanta/snowmock/issues/1282)) ([231ba52](https://github.com/yusukensanta/snowmock/commit/231ba529d531d55a435532f90862de0447493886))
* **sql:** CONNECT BY refuses what Snowflake refuses ([#1247](https://github.com/yusukensanta/snowmock/issues/1247)) ([7fc3ad5](https://github.com/yusukensanta/snowmock/commit/7fc3ad5eaa32732918e16f91c29fa7bad3480d26))
* **sql:** CREATE VIEW refuses a text that is no query ([#1243](https://github.com/yusukensanta/snowmock/issues/1243)) ([a8a352f](https://github.com/yusukensanta/snowmock/commit/a8a352fa2c66ecf5807d28aff32f043757bc4140))
* **sql:** ignore a column list after a recursion's reference to itself ([#1215](https://github.com/yusukensanta/snowmock/issues/1215)) ([984dce6](https://github.com/yusukensanta/snowmock/commit/984dce663c8fe612a2be27528128e4ee2332d555))
* **storage:** the crate alone formats an instant in a named time zone ([#1198](https://github.com/yusukensanta/snowmock/issues/1198)) ([104af3e](https://github.com/yusukensanta/snowmock/commit/104af3e1ed1ba1766ac0c2460585cc8fc88daa18)), closes [#1094](https://github.com/yusukensanta/snowmock/issues/1094)


### Performance Improvements

* **service:** a bulk INSERT of text arrays loads them as a table ([#1203](https://github.com/yusukensanta/snowmock/issues/1203)) ([7e192f0](https://github.com/yusukensanta/snowmock/commit/7e192f0ef056a88421e5c6b264c3c9c980212589))
* **service:** binary literals load with the other literal rows ([#1235](https://github.com/yusukensanta/snowmock/issues/1235)) ([d088960](https://github.com/yusukensanta/snowmock/commit/d088960f72f4b07e0d971c4ae6c4f57aac42d261))
* **service:** load an INSERT of literal rows as a table ([#1228](https://github.com/yusukensanta/snowmock/issues/1228)) ([78dc3af](https://github.com/yusukensanta/snowmock/commit/78dc3afb3c07e5acbc2c4086339497860b26aea4))
* **sql:** a statement without a placeholder is not parsed twice ([#1275](https://github.com/yusukensanta/snowmock/issues/1275)) ([41b3bde](https://github.com/yusukensanta/snowmock/commit/41b3bde450e7df4cf346d11bf685ebe1a23fa493))
* **sql:** masking a long program text no longer takes quadratic time ([#1291](https://github.com/yusukensanta/snowmock/issues/1291)) ([1b9b1f4](https://github.com/yusukensanta/snowmock/commit/1b9b1f4cd70f8f23d40ad12c23656d415b81f544))
* **sql:** search for comment ends and joined values without a byte-by-byte loop ([#1312](https://github.com/yusukensanta/snowmock/issues/1312)) ([d9f88d7](https://github.com/yusukensanta/snowmock/commit/d9f88d7ff35ccc0e8e722ab7811e21ae4d20212d))


### Security

* **server:** a server no longer starts on a data directory whose stored passwords and keys can't be removed; it fails with SNOWMOCK-0004 ([#1255](https://github.com/yusukensanta/snowmock/issues/1255)) ([3efcd74](https://github.com/yusukensanta/snowmock/commit/3efcd74511d26bd33fdb7f4f61b2c39f7bd783cb))
* **sql:** v0.20.0 and older kept a password or key written in a CREATE or ALTER USER, SECRET or INTEGRATION statement inside a task, pipe, alert, procedure or function in clear in the data directory. Opening the directory masks it. Replace a real one: old logs, copies and backups still hold it ([#1255](https://github.com/yusukensanta/snowmock/issues/1255)) ([3efcd74](https://github.com/yusukensanta/snowmock/commit/3efcd74511d26bd33fdb7f4f61b2c39f7bd783cb))


### Deletes Data

* **service:** opening a data directory replaces a password or key in the stored text of a task, pipe, alert, procedure or function with ********; the value can't be got back ([#1255](https://github.com/yusukensanta/snowmock/issues/1255)) ([3efcd74](https://github.com/yusukensanta/snowmock/commit/3efcd74511d26bd33fdb7f4f61b2c39f7bd783cb))


### Changed Answers

* **exec:** a set operation around a FLOAT branch and a subquery whose column mixes numbers and texts is now a FLOAT, as on Snowflake, where it was a NUMBER(30,15) ([#1313](https://github.com/yusukensanta/snowmock/issues/1313)) ([91683b6](https://github.com/yusukensanta/snowmock/commit/91683b6f9b33439e2173e51f9b8e7fccf6b1932d))
* **exec:** a text compared with a number is no longer rounded to the number's scale: '1.6' = 1 + 1 is false, and '1.6' = 2 is false instead of error 100038 ([#1261](https://github.com/yusukensanta/snowmock/issues/1261)) ([aed207e](https://github.com/yusukensanta/snowmock/commit/aed207e38df210915876e8081ff0cbe64806b818))
* **exec:** COPY INTO &lt;location&gt; as Parquet writes a VARIANT string without its quotes, and JSON null as NULL ([#1267](https://github.com/yusukensanta/snowmock/issues/1267)) ([8cb30d6](https://github.com/yusukensanta/snowmock/commit/8cb30d6587f49efc65381834a395cb94fb4a17e1))
* **exec:** in a set operation, a literal read through a subquery or CTE has the NUMBER type of its digits, not NUMBER(38,0) or NUMBER(18,5): a text literal there beside numbers gives 2, not 2.00000 ([#1278](https://github.com/yusukensanta/snowmock/issues/1278)) ([dadb5ab](https://github.com/yusukensanta/snowmock/commit/dadb5ab0e782a294300299984c473339114e8b3f))
* **exec:** over a set operation with a column of numbers and texts, IFF, CASE, ||, functions and writes into a text column read a number: over 1 and '2', x || 'a' is 1a, not 1.00000a, and a text column stores 1, not 1.00000 ([#1233](https://github.com/yusukensanta/snowmock/issues/1233)) ([c5edbb3](https://github.com/yusukensanta/snowmock/commit/c5edbb3e4bb24ceff3e820ca14e3b51c6112f0af))
* **exec:** unary minus of such a column gives a whole number: over 1 and '2', -x is -2, not -2.0 ([#1233](https://github.com/yusukensanta/snowmock/issues/1233)) ([c5edbb3](https://github.com/yusukensanta/snowmock/commit/c5edbb3e4bb24ceff3e820ca14e3b51c6112f0af))
* **exec:** with BINARY_OUTPUT_FORMAT = 'BASE64', a computed binary value in an INSERT's VALUES list is stored as its bytes; before, some values were stored as other bytes ([#1260](https://github.com/yusukensanta/snowmock/issues/1260)) ([da539e8](https://github.com/yusukensanta/snowmock/commit/da539e859287b4a05db1e04a03c81310055acb0a))
* **server:** a request sent again with the same requestId and a retry mark (retryCount, or retry=true) no longer runs its statement again: it gets the first run's answer ([#1284](https://github.com/yusukensanta/snowmock/issues/1284)) ([3636b1e](https://github.com/yusukensanta/snowmock/commit/3636b1eacd27d310940b7d1464095c0348321a76))
* **server:** a statement sent asynchronously (execute_async, collect_nowait, asyncExec) is answered before it has run. Its status is RUNNING until it ends, and it fails when its status or result is read, no longer when it is sent ([#1299](https://github.com/yusukensanta/snowmock/issues/1299)) ([e3e2e13](https://github.com/yusukensanta/snowmock/commit/e3e2e1391b9b8947464aa4a345741fd6a29da376))
* **server:** a statement still running after 45 seconds is answered with code 333333 and a getResultUrl to ask for its result, as on Snowflake, where the request waited for it; drivers follow it by themselves, a client of your own must too. --answer-within sets the seconds ([#1273](https://github.com/yusukensanta/snowmock/issues/1273)) ([a50f5b4](https://github.com/yusukensanta/snowmock/commit/a50f5b46aed20a1debff811c768026a48114b68e))
* **server:** GET /api/v2/databases and /api/v2/databases/{name} give the name of a database that needs quotes with its quotes, as SHOW AS RESOURCE DATABASES does on Snowflake; v0.20.0 gave it without ([#1294](https://github.com/yusukensanta/snowmock/issues/1294)) ([0fc7aa5](https://github.com/yusukensanta/snowmock/commit/0fc7aa53747fbe98bbb96b80f491f7f7be1a9663))
* **server:** GET /api/v2/databases lists only what like, startsWith, showLimit and fromName ask for; v0.20.0 ignored them and listed every database ([#1294](https://github.com/yusukensanta/snowmock/issues/1294)) ([0fc7aa5](https://github.com/yusukensanta/snowmock/commit/0fc7aa53747fbe98bbb96b80f491f7f7be1a9663))
* **server:** GET /api/v2/databases/{database}/schemas gives the name of a schema that needs quotes with its quotes; v0.20.0 gave it without ([#1308](https://github.com/yusukensanta/snowmock/issues/1308)) ([cf56617](https://github.com/yusukensanta/snowmock/commit/cf56617eb164efece49d174bae22db305cd02dcb))
* **server:** GET /api/v2/databases/{database}/schemas lists only what like, startsWith, showLimit and fromName ask for; v0.20.0 ignored them and listed every schema ([#1308](https://github.com/yusukensanta/snowmock/issues/1308)) ([cf56617](https://github.com/yusukensanta/snowmock/commit/cf56617eb164efece49d174bae22db305cd02dcb))
* **server:** GET /api/v2/databases/{database}/schemas/{schema}/tables lists only what like, startsWith, showLimit and fromName ask for; v0.20.0 ignored them and listed every table ([#1314](https://github.com/yusukensanta/snowmock/issues/1314)) ([20eba91](https://github.com/yusukensanta/snowmock/commit/20eba91401ff9a43948ac7c819965b69c6361247))
* **server:** SYSTEM$CANCEL_QUERY and SYSTEM$CANCEL_ALL_QUERIES, in a SELECT, cancel a statement of their own session that still runs, where they waited for it to end ([#1299](https://github.com/yusukensanta/snowmock/issues/1299)) ([e3e2e13](https://github.com/yusukensanta/snowmock/commit/e3e2e1391b9b8947464aa4a345741fd6a29da376))
* **service:** a large COPY loads its rows and gives sequence and AUTOINCREMENT values in the order of the file, and names the first bad row; before, the order and the named row could differ from run to run ([#1253](https://github.com/yusukensanta/snowmock/issues/1253)) ([35995a5](https://github.com/yusukensanta/snowmock/commit/35995a509e5635e32e17bd09ee3638c63aa45f79))
* **service:** a statement that a driver asks to abort (`statement.cancel()` of the Node.js driver, `abort_query` of the Python connector) now ends with 000604 and changes nothing, where it ran to its end ([#1245](https://github.com/yusukensanta/snowmock/issues/1245)) ([2d62b4d](https://github.com/yusukensanta/snowmock/commit/2d62b4df757fcb490dfb29afe0618d31956b19dd))
* **service:** after a COPY that fails, sequences and AUTOINCREMENT columns go on from where they were before it, and SHOW SEQUENCES shows the same next_value; before, the failed load used numbers up ([#1244](https://github.com/yusukensanta/snowmock/issues/1244)) ([15093f0](https://github.com/yusukensanta/snowmock/commit/15093f0c38e0fbe3c37e9af38c9df433d7309126))
* **service:** after a failed bulk INSERT with text array bindings, a sequence default or AUTOINCREMENT column goes on from one number a row further; before, two a row ([#1203](https://github.com/yusukensanta/snowmock/issues/1203)) ([7e192f0](https://github.com/yusukensanta/snowmock/commit/7e192f0ef056a88421e5c6b264c3c9c980212589))
* **service:** after a failed INSERT of literal rows (a NOT NULL violation, for one), a sequence default or AUTOINCREMENT column goes on from one number a row further; before, two a row ([#1228](https://github.com/yusukensanta/snowmock/issues/1228)) ([78dc3af](https://github.com/yusukensanta/snowmock/commit/78dc3afb3c07e5acbc2c4086339497860b26aea4))
* **service:** ALTER TABLE with several column changes answers with the message of the last change that had nothing to do, such as "Not null constraint does not exist for column 'B'"; v0.20.0 named the first such change, or answered "Statement executed successfully." ([#1232](https://github.com/yusukensanta/snowmock/issues/1232)) ([bfb724c](https://github.com/yusukensanta/snowmock/commit/bfb724c30ce215a23ca31439fce41cfdc23bcc91))
* **service:** DESCRIBE TABLE and INFORMATION_SCHEMA.COLUMNS show the default of a column of a new table in Snowflake's form: NVL2(1, 2, 3) as IFF(1 IS NOT NULL, 2, 3), TO_DATE('2024-01-01') as CAST('2024-01-01' AS DATE) ([#1211](https://github.com/yusukensanta/snowmock/issues/1211)) ([ea03ffa](https://github.com/yusukensanta/snowmock/commit/ea03ffa27b8d502d4d52c47d05328eaf813ec123))
* **service:** GET_DDL of a CSV file format writes an option given as 'auto', such as DATE_FORMAT = 'auto'; v0.20.0 left it out ([#1205](https://github.com/yusukensanta/snowmock/issues/1205)) ([3fab959](https://github.com/yusukensanta/snowmock/commit/3fab95949b74a3e9dc518b820350a081d96da035))
* **service:** GET_DDL of a table no longer writes a foreign key whose referenced table was dropped ([#1211](https://github.com/yusukensanta/snowmock/issues/1211)) ([ea03ffa](https://github.com/yusukensanta/snowmock/commit/ea03ffa27b8d502d4d52c47d05328eaf813ec123))
* **service:** INSERT ALL and INSERT FIRST give AUTOINCREMENT and sequence values in the order of the source ([#1277](https://github.com/yusukensanta/snowmock/issues/1277)) ([125a3cb](https://github.com/yusukensanta/snowmock/commit/125a3cb5a6afe73b4a0f4eec95beb402e9cd2b69))
* **service:** SYSTEM$CANCEL_ALL_QUERIES of the caller's session now cancels the statements that wait in it (they fail with 000604) and counts them, where it answered "0 cancelled." and they ran ([#1254](https://github.com/yusukensanta/snowmock/issues/1254)) ([103b11e](https://github.com/yusukensanta/snowmock/commit/103b11e4c96c7e7c828552c74594e5cd0b7157fb))
* **service:** with BINARY_OUTPUT_FORMAT = 'BASE64', an X'..' literal in a VALUES list of constants is stored as written; before, some were stored as other bytes (X'000000' as two) ([#1235](https://github.com/yusukensanta/snowmock/issues/1235)) ([d088960](https://github.com/yusukensanta/snowmock/commit/d088960f72f4b07e0d971c4ae6c4f57aac42d261))
* **sql:** a column list after a recursive CTE's reference to itself is ignored, as on Snowflake: some statements, such as one with `x.* exclude n from r x(k, n)`, returned too few rows before ([#1215](https://github.com/yusukensanta/snowmock/issues/1215)) ([984dce6](https://github.com/yusukensanta/snowmock/commit/984dce663c8fe612a2be27528128e4ee2332d555))
* **sql:** an unaliased PIVOT value 'a'::CHAR (or CHARACTER, NCHAR) names its column CAST('a' AS VARCHAR(1)), as on Snowflake. It was CAST('a' AS VARCHAR(134217728)) ([#1236](https://github.com/yusukensanta/snowmock/issues/1236)) ([fca8f13](https://github.com/yusukensanta/snowmock/commit/fca8f132a4f2fbf16f18999b2dfa129e16d6824d))
* **sql:** beside CONNECT BY, t.LEVEL is the level of the row also where the table t has a column LEVEL, and MAX(LEVEL) is that column ([#1247](https://github.com/yusukensanta/snowmock/issues/1247)) ([7fc3ad5](https://github.com/yusukensanta/snowmock/commit/7fc3ad5eaa32732918e16f91c29fa7bad3480d26))
* **sql:** GET_DDL, SHOW TASKS and DESCRIBE show ******** for a password or key in the text of a task, pipe, alert, procedure or function, where v0.20.0 showed the value ([#1255](https://github.com/yusukensanta/snowmock/issues/1255)) ([3efcd74](https://github.com/yusukensanta/snowmock/commit/3efcd74511d26bd33fdb7f4f61b2c39f7bd783cb))
* **sql:** in a `CONNECT BY` query, `PRIOR x` reads the item of the SELECT list named `x` where that isn't the column `x`, as on Snowflake; it read the column ([#1282](https://github.com/yusukensanta/snowmock/issues/1282)) ([231ba52](https://github.com/yusukensanta/snowmock/commit/231ba529d531d55a435532f90862de0447493886))
* **sql:** in a query with `CONNECT BY`, `?` binds in the SELECT list or `WHERE` and in `START WITH` or `CONNECT BY` could take each other's values; each now takes its value in the order of the text ([#1262](https://github.com/yusukensanta/snowmock/issues/1262)) ([b688798](https://github.com/yusukensanta/snowmock/commit/b68879848077ebb57c055f79f7d5855500c8eabb))
* **sql:** TOP n beside CONNECT BY is ignored, as Snowflake does, and every row comes back. LIMIT n cuts ([#1247](https://github.com/yusukensanta/snowmock/issues/1247)) ([7fc3ad5](https://github.com/yusukensanta/snowmock/commit/7fc3ad5eaa32732918e16f91c29fa7bad3480d26))
* **sql:** under WITH RECURSIVE, or beside a recursive CTE, a UNION CTE that doesn't read itself now applies its ORDER BY, LIMIT, OFFSET and FETCH: it returned all rows before ([#1209](https://github.com/yusukensanta/snowmock/issues/1209)) ([7d21c2b](https://github.com/yusukensanta/snowmock/commit/7d21c2b44d7bd35506ba7a910ed85613f7125111))


### Statements Refused Now

* **exec:** a column's text of more than 13 digits before the point compared with a number literal fails with 100039, as Snowflake fails it ([#1261](https://github.com/yusukensanta/snowmock/issues/1261)) ([aed207e](https://github.com/yusukensanta/snowmock/commit/aed207e38df210915876e8081ff0cbe64806b818))
* **exec:** a RANGE frame of months and days whose start can be behind its end in some month fails with SNOWMOCK-0001; on some data v0.20.0 returned rows for it ([#1296](https://github.com/yusukensanta/snowmock/issues/1296)) ([9666416](https://github.com/yusukensanta/snowmock/commit/966641617a939bcf31d9f1aac1602284dd38d0d2))
* **exec:** a RANGE frame with an interval offset below zero fails with 010055, as on Snowflake. Over a DATE key, and over some timestamp offsets, v0.20.0 returned rows for it ([#1296](https://github.com/yusukensanta/snowmock/issues/1296)) ([9666416](https://github.com/yusukensanta/snowmock/commit/966641617a939bcf31d9f1aac1602284dd38d0d2))
* **exec:** a text column compared with a NUMBER column or expression reads both with five decimal places, so a number of more than 33 digits fails with 100046 or 100039, as on Snowflake ([#1261](https://github.com/yusukensanta/snowmock/issues/1261)) ([aed207e](https://github.com/yusukensanta/snowmock/commit/aed207e38df210915876e8081ff0cbe64806b818))
* **exec:** ABS of -2^127, as ABS(BITSHIFTLEFT(1, 127)), fails with 100046, as on Snowflake; v0.20.0 returned -2^127 ([#1210](https://github.com/yusukensanta/snowmock/issues/1210)) ([ac0c707](https://github.com/yusukensanta/snowmock/commit/ac0c7070e7fdd644841ffd112a12c8b9f82191c0))
* **exec:** casting the difference of two timestamps, giving it to a function such as TO_VARCHAR or CONCAT, or writing it into a column fails with SNOWMOCK-0001. v0.20.0 answered with the engine's text (PT86400S) or nanoseconds, which Snowflake doesn't give. Use DATEDIFF ([#1306](https://github.com/yusukensanta/snowmock/issues/1306)) ([8971cd1](https://github.com/yusukensanta/snowmock/commit/8971cd1e80f9eefe70f731c15c0d52d400829e0a))
* **exec:** COPY INTO &lt;location&gt; as Parquet of a NOT NULL VARIANT column that holds JSON null fails with 100071, as on Snowflake ([#1267](https://github.com/yusukensanta/snowmock/issues/1267)) ([8cb30d6](https://github.com/yusukensanta/snowmock/commit/8cb30d6587f49efc65381834a395cb94fb4a17e1))
* **exec:** CREATE TABLE AS over such a union makes a narrower NUMBER column, so a later insert of a larger value fails with 100046 ([#1278](https://github.com/yusukensanta/snowmock/issues/1278)) ([dadb5ab](https://github.com/yusukensanta/snowmock/commit/dadb5ab0e782a294300299984c473339114e8b3f))
* **exec:** t::NUMBER(18,5) + 1 with GROUP BY t + 1, where t is a text column of a subquery or VALUES list, fails with 001104 ([#1233](https://github.com/yusukensanta/snowmock/issues/1233)) ([c5edbb3](https://github.com/yusukensanta/snowmock/commit/c5edbb3e4bb24ceff3e820ca14e3b51c6112f0af))
* **server:** a request sent again as a retry whose first result was too large or too old to keep fails with SNOWMOCK-0005, where it ran again ([#1284](https://github.com/yusukensanta/snowmock/issues/1284)) ([3636b1e](https://github.com/yusukensanta/snowmock/commit/3636b1eacd27d310940b7d1464095c0348321a76))
* **server:** GET /api/v2/databases with history=true, showLimit=0, a showLimit over 10000 or a query parameter snowmock doesn't know is answered with status 400; v0.20.0 ignored every parameter ([#1294](https://github.com/yusukensanta/snowmock/issues/1294)) ([0fc7aa5](https://github.com/yusukensanta/snowmock/commit/0fc7aa53747fbe98bbb96b80f491f7f7be1a9663))
* **server:** GET /api/v2/databases/{database}/schemas with history=true, showLimit=0, a showLimit over 10000 or a query parameter snowmock doesn't know is answered with status 400; v0.20.0 ignored every parameter ([#1308](https://github.com/yusukensanta/snowmock/issues/1308)) ([cf56617](https://github.com/yusukensanta/snowmock/commit/cf56617eb164efece49d174bae22db305cd02dcb))
* **server:** GET /api/v2/databases/{database}/schemas/{schema}/tables with history=true, deep=true, showLimit=0, a showLimit over 10000 or a query parameter snowmock doesn't know is answered with status 400; v0.20.0 ignored every parameter ([#1314](https://github.com/yusukensanta/snowmock/issues/1314)) ([20eba91](https://github.com/yusukensanta/snowmock/commit/20eba91401ff9a43948ac7c819965b69c6361247))
* **service:** a request that would have to wait is refused with SNOWMOCK-0003 (SQLSTATE 53000) when 10,000 requests already wait, over all sessions together, or when the texts and binds of those that wait would pass 1 GB ([#1225](https://github.com/yusukensanta/snowmock/issues/1225)) ([4e375c8](https://github.com/yusukensanta/snowmock/commit/4e375c84e1449b75b0a7758b9c5a1877de09d2b0))
* **service:** a statement that runs longer than STATEMENT_TIMEOUT_IN_SECONDS (of the session, the request such as execute(timeout=) of the Python connector 5.x, or the current warehouse) now fails with 000630 and changes nothing, where the value was ignored ([#1258](https://github.com/yusukensanta/snowmock/issues/1258)) ([9a83092](https://github.com/yusukensanta/snowmock/commit/9a8309251d2eb5e4cf6595ed769d6b6fa2d8b1ce))
* **service:** ALTER ... RENAME TO and UNDROP onto the name of an object of another of these kinds fail with 002002 ([#1226](https://github.com/yusukensanta/snowmock/issues/1226)) ([d4526e0](https://github.com/yusukensanta/snowmock/commit/d4526e07519b9bd85713879a4fed3d1a252b923c))
* **service:** CREATE of a table, view, dynamic table, materialized view or event table with the name of an object of another of these kinds fails with 001998, also with OR REPLACE or IF NOT EXISTS; v0.20.0 created it beside the other ([#1226](https://github.com/yusukensanta/snowmock/issues/1226)) ([d4526e0](https://github.com/yusukensanta/snowmock/commit/d4526e07519b9bd85713879a4fed3d1a252b923c))
* **service:** CREATE VIEW over a query that repeats a column name in USING, * REPLACE or UNPIVOT fails with 002025. Such a view was created and failed when read ([#1247](https://github.com/yusukensanta/snowmock/issues/1247)) ([7fc3ad5](https://github.com/yusukensanta/snowmock/commit/7fc3ad5eaa32732918e16f91c29fa7bad3480d26))
* **sql:** `PRIOR x` of an item that a condition can't have (such as an unaliased `CONNECT_BY_ROOT x` beside `PRIOR x`), `WHERE x` after `CONNECT_BY_ROOT x`, a subquery of `WHERE` with a `FROM` that names such an `x`, and a name of the list in `WHERE` over `* RENAME` fail with SNOWMOCK-0001 ([#1282](https://github.com/yusukensanta/snowmock/issues/1282)) ([231ba52](https://github.com/yusukensanta/snowmock/commit/231ba529d531d55a435532f90862de0447493886))
* **sql:** a binary literal with an odd number of digits, such as X'ABC', fails with 001832 (090203 in the body of a function), also in a statement that a stored procedure runs. v0.20.0 took it as 0ABC ([#1279](https://github.com/yusukensanta/snowmock/issues/1279)) ([cf8bc07](https://github.com/yusukensanta/snowmock/commit/cf8bc07449c772171bc6ff795445a8c2f6845f66))
* **sql:** a cast to DECIMAL with a negative scale, which gave wrong values, such as 0 for 1.5 as DECIMAL(38,-1) (001812). A view with such a cast fails when it is read ([#1309](https://github.com/yusukensanta/snowmock/issues/1309)) ([dc76931](https://github.com/yusukensanta/snowmock/commit/dc769311735be30ee50e4ac274a11e35d06087a6))
* **sql:** a recursive part that uses the names of the column list after a recursive CTE's reference to itself, as `select m + 1 from r x(m)`, fails with 000904, as on Snowflake ([#1215](https://github.com/yusukensanta/snowmock/issues/1215)) ([984dce6](https://github.com/yusukensanta/snowmock/commit/984dce663c8fe612a2be27528128e4ee2332d555))
* **sql:** beside CONNECT BY, a window function in the SELECT list fails with 001123 ([#1247](https://github.com/yusukensanta/snowmock/issues/1247)) ([7fc3ad5](https://github.com/yusukensanta/snowmock/commit/7fc3ad5eaa32732918e16f91c29fa7bad3480d26))
* **sql:** beside CONNECT BY, an expression around an aggregate such as MAX(id) + 1 fails with 000979 ([#1247](https://github.com/yusukensanta/snowmock/issues/1247)) ([7fc3ad5](https://github.com/yusukensanta/snowmock/commit/7fc3ad5eaa32732918e16f91c29fa7bad3480d26))
* **sql:** beside CONNECT BY, LEVEL in an aggregate such as MAX(LEVEL) fails with 000904, unless the table has a column LEVEL. Aggregate over a subquery with the hierarchy instead ([#1247](https://github.com/yusukensanta/snowmock/issues/1247)) ([7fc3ad5](https://github.com/yusukensanta/snowmock/commit/7fc3ad5eaa32732918e16f91c29fa7bad3480d26))
* **sql:** beside CONNECT BY, SYS_CONNECT_BY_PATH in an aggregate fails with 002139 ([#1247](https://github.com/yusukensanta/snowmock/issues/1247)) ([7fc3ad5](https://github.com/yusukensanta/snowmock/commit/7fc3ad5eaa32732918e16f91c29fa7bad3480d26))
* **sql:** beside CONNECT BY, two result columns of one name fail with 002025, also in CREATE VIEW, unless the SELECT list has an aggregate ([#1247](https://github.com/yusukensanta/snowmock/issues/1247)) ([7fc3ad5](https://github.com/yusukensanta/snowmock/commit/7fc3ad5eaa32732918e16f91c29fa7bad3480d26))
* **sql:** CREATE VIEW with a query that doesn't start with SELECT, WITH, VALUES, TABLE or a bracket, or with unpaired brackets (001003). Such a view was created and failed when read ([#1243](https://github.com/yusukensanta/snowmock/issues/1243)) ([a8a352f](https://github.com/yusukensanta/snowmock/commit/a8a352fa2c66ecf5807d28aff32f043757bc4140))
* **sql:** CREATE VIEW, CREATE FUNCTION and CREATE PROCEDURE with a NUMBER type that has a negative scale, a scale over 38, a precision over 38 or a scale over its precision (001812, 001811, 000922); v0.20.0 created them, and the view failed when it was read ([#1309](https://github.com/yusukensanta/snowmock/issues/1309)) ([dc76931](https://github.com/yusukensanta/snowmock/commit/dc769311735be30ee50e4ac274a11e35d06087a6))
* **sql:** in a `CONNECT BY` query, `WHERE x` where `x` is a column and another item of the SELECT list is named `x` fails with 002025, as on Snowflake ([#1282](https://github.com/yusukensanta/snowmock/issues/1282)) ([231ba52](https://github.com/yusukensanta/snowmock/commit/231ba529d531d55a435532f90862de0447493886))
* **sql:** under WITH RECURSIVE, the ORDER BY, LIMIT, OFFSET and FETCH of a UNION CTE that doesn't read itself are now read, so a bad one fails: an unknown name in ORDER BY (000904), a division by zero in a key (100051), a position past the columns or a LIMIT that is not a number (SNOWMOCK-0001) ([#1209](https://github.com/yusukensanta/snowmock/issues/1209)) ([7d21c2b](https://github.com/yusukensanta/snowmock/commit/7d21c2b44d7bd35506ba7a910ed85613f7125111))

## [0.20.0](https://github.com/yusukensanta/snowmock/compare/v0.19.0...v0.20.0) (2026-12-28)


### Features

* **exec:** a VARIANT holds timestamps of every year ([#1185](https://github.com/yusukensanta/snowmock/issues/1185)) ([1d199cc](https://github.com/yusukensanta/snowmock/commit/1d199cc4464332280d09880f526b823164226c69))
* **exec:** Parquet timestamps of every year, in and out ([#1188](https://github.com/yusukensanta/snowmock/issues/1188)) ([f50f907](https://github.com/yusukensanta/snowmock/commit/f50f907f61b56ec5d5c9246feaf240178bd50e83)), closes [#968](https://github.com/yusukensanta/snowmock/issues/968)
* **exec:** timestamps of the years 0 to 9999 ([#1173](https://github.com/yusukensanta/snowmock/issues/1173)) ([b86603e](https://github.com/yusukensanta/snowmock/commit/b86603ec8df4811320ed2ccd4bfa223bb129665c))


### Bug Fixes

* **sql:** the API_KEY of an API integration is masked ([#1181](https://github.com/yusukensanta/snowmock/issues/1181)) ([e54990c](https://github.com/yusukensanta/snowmock/commit/e54990c9002b6c91cfaa66ddc4c28ffd5a0fd5d9))
* **storage:** a staged Parquet file has a limit on what it gives ([#1177](https://github.com/yusukensanta/snowmock/issues/1177)) ([10a2360](https://github.com/yusukensanta/snowmock/commit/10a236055a5c437b1b6383cb4e33b1e63fc13074))


### Performance Improvements

* **service:** a typed COPY loads its records as a table, not as a VALUES list ([#1191](https://github.com/yusukensanta/snowmock/issues/1191)) ([1f7bf99](https://github.com/yusukensanta/snowmock/commit/1f7bf99672cd48a7c7f9477374aa4cfc5048fb11))


### Security

* **sql:** v0.19.0 and older kept the API_KEY of an API integration in clear in the data directory, DESCRIBE INTEGRATION showed it and the debug log held it. This version removes it when it opens a data directory and shows ********. If a real key was given to an older version, replace the key: old log files and copies of the data directory still hold it ([#1181](https://github.com/yusukensanta/snowmock/issues/1181)) ([e54990c](https://github.com/yusukensanta/snowmock/commit/e54990c9002b6c91cfaa66ddc4c28ffd5a0fd5d9))


### Deletes Data

* **catalog:** opening a data directory removes the stored API_KEY of every API integration. An older version that opens the directory afterwards finds no key ([#1181](https://github.com/yusukensanta/snowmock/issues/1181)) ([e54990c](https://github.com/yusukensanta/snowmock/commit/e54990c9002b6c91cfaa66ddc4c28ffd5a0fd5d9))


### Not Readable By Older Versions

* **storage:** a table column that this version filled with a timestamp outside 1677-09-21 to 2262-04-11, in a TIMESTAMP column or inside a VARIANT, ARRAY or OBJECT. v0.19.0 and older fail to read that column (they don't answer with another value) and read the table's other columns and all other tables as before. Tables without such a value are written as before ([#1173](https://github.com/yusukensanta/snowmock/issues/1173)) ([b86603e](https://github.com/yusukensanta/snowmock/commit/b86603ec8df4811320ed2ccd4bfa223bb129665c)) ([#1185](https://github.com/yusukensanta/snowmock/issues/1185)) ([1d199cc](https://github.com/yusukensanta/snowmock/commit/1d199cc4464332280d09880f526b823164226c69))


### Changed Answers

* **exec:** a timestamp of the years 0 to 9999 is an answer where it was an error (000013), in casts, DATEADD, constants, table columns and semi-structured values. TRY_CAST, TRY_TO_TIMESTAMP and the like give the timestamp where they gave NULL: TRY_CAST('9999-12-31' AS TIMESTAMP_NTZ) ([#1173](https://github.com/yusukensanta/snowmock/issues/1173)) ([b86603e](https://github.com/yusukensanta/snowmock/commit/b86603ec8df4811320ed2ccd4bfa223bb129665c))
* **service:** a COPY INTO a table that fails takes one number of a sequence or AUTOINCREMENT column for each row, not two. Snowflake takes none ([#1186](https://github.com/yusukensanta/snowmock/issues/1186)) ([#1191](https://github.com/yusukensanta/snowmock/issues/1191)) ([1f7bf99](https://github.com/yusukensanta/snowmock/commit/1f7bf99672cd48a7c7f9477374aa4cfc5048fb11))


### Statements Refused Now

* **storage:** a Parquet file in a stage that gives more than 1 GiB when read (SNOWMOCK-0002). --max-staged-file-size sets the limit ([#1177](https://github.com/yusukensanta/snowmock/issues/1177)) ([10a2360](https://github.com/yusukensanta/snowmock/commit/10a236055a5c437b1b6383cb4e33b1e63fc13074))

## [0.19.0](https://github.com/yusukensanta/snowmock/compare/v0.18.0...v0.19.0) (2026-12-28)


### ⚠ BREAKING CHANGES

* **server:** the binary no longer accepts connections from other machines by default. Start it with --host 0.0.0.0 (or SNOWMOCK_HOST=0.0.0.0) to get the behaviour of v0.18.0 and earlier. The container images are unchanged.

### Features

* **catalog:** Snowflake's columns for SHOW DATABASE ROLES, and database roles in the Terraform suite ([#1158](https://github.com/yusukensanta/snowmock/issues/1158)) ([cad5d43](https://github.com/yusukensanta/snowmock/commit/cad5d43845dbb227339f758a32f637adf9eb427c))
* **exec:** timestamps are 128-bit bytes in the engine ([#1162](https://github.com/yusukensanta/snowmock/issues/1162)) ([6b584a4](https://github.com/yusukensanta/snowmock/commit/6b584a4365f6a09385dd8e19778380ff47c7c76e))
* **server:** listen on 127.0.0.1 unless --host says otherwise ([#1166](https://github.com/yusukensanta/snowmock/issues/1166)) ([b701761](https://github.com/yusukensanta/snowmock/commit/b701761849b9d26477625374eca3336d72ae9660))
* **service:** grant database roles, and show who has them ([#1154](https://github.com/yusukensanta/snowmock/issues/1154)) ([f666e82](https://github.com/yusukensanta/snowmock/commit/f666e82f40628923af732919ea63a1a8d290f575))
* **service:** privileges for database roles ([#1153](https://github.com/yusukensanta/snowmock/issues/1153)) ([fee9bc6](https://github.com/yusukensanta/snowmock/commit/fee9bc6d07cd5303a2398dcb41a3cfd26436d7b2))
* **sql:** external stages are definitions, and their secrets are not kept ([#1150](https://github.com/yusukensanta/snowmock/issues/1150)) ([aacdc74](https://github.com/yusukensanta/snowmock/commit/aacdc74a3f386cebc8380e9ca8b219c20958a9ea))
* **sql:** read recursive views ([#1164](https://github.com/yusukensanta/snowmock/issues/1164)) ([a108c5c](https://github.com/yusukensanta/snowmock/commit/a108c5c62f8a8ccc9cbfefe540b410b18e14638f))


### Bug Fixes

* **exec:** a compressed staged file has a limit on what it gives ([#1167](https://github.com/yusukensanta/snowmock/issues/1167)) ([a3ec590](https://github.com/yusukensanta/snowmock/commit/a3ec59020243b855c6c656770b4c8161abeab3e7)), closes [#1165](https://github.com/yusukensanta/snowmock/issues/1165)
* **exec:** a UNION BY NAME in another one keeps its columns and values ([#1163](https://github.com/yusukensanta/snowmock/issues/1163)) ([d751e50](https://github.com/yusukensanta/snowmock/commit/d751e50c2b779949e8d745d10050b65f17cb90f6))
* **exec:** mixed columns beside a timestamp, as on Snowflake ([#1151](https://github.com/yusukensanta/snowmock/issues/1151)) ([b25180d](https://github.com/yusukensanta/snowmock/commit/b25180d8d6bb9298f5ce70b6c166b49fa0be4e5e))
* **exec:** no other bytes are taken for a timestamp ([#1169](https://github.com/yusukensanta/snowmock/issues/1169)) ([c44d23c](https://github.com/yusukensanta/snowmock/commit/c44d23ca56be6ac1e0deeb44f89127d86bb85428))
* **exec:** summer time goes on after 2099 ([#1172](https://github.com/yusukensanta/snowmock/issues/1172)) ([1097177](https://github.com/yusukensanta/snowmock/commit/10971770a2cbd0cebf3c39c13896bbdb7c78da28))
* **server:** the debug log hides passwords and other secrets ([#1175](https://github.com/yusukensanta/snowmock/issues/1175)) ([8402afa](https://github.com/yusukensanta/snowmock/commit/8402afa8aa25f6fdaa63c896061188f7c583fd9e))
* **sql:** an aggregate in a multi-table INSERT is Snowflake's error ([#1143](https://github.com/yusukensanta/snowmock/issues/1143)) ([cba19c8](https://github.com/yusukensanta/snowmock/commit/cba19c86a3cb0b92fb3afd36214da19175142745))
* **sql:** SHOW DATABASE ROLES IN &lt;name&gt; lists that database ([#1160](https://github.com/yusukensanta/snowmock/issues/1160)) ([1f64862](https://github.com/yusukensanta/snowmock/commit/1f64862e50a730d1e8428fe075dcb480363d1eef))

## [0.18.0](https://github.com/yusukensanta/snowmock/compare/v0.17.0...v0.18.0) (2026-12-27)


### Features

* **catalog:** store grants to and of database roles apart ([#1152](https://github.com/yusukensanta/snowmock/issues/1152)) ([7d9aeef](https://github.com/yusukensanta/snowmock/commit/7d9aeefda40adb180e8795abe5b3172a8fe7969f))
* **exec:** an unload writes columns in the file format's date and binary formats ([#1130](https://github.com/yusukensanta/snowmock/issues/1130)) ([caffe45](https://github.com/yusukensanta/snowmock/commit/caffe45ad9cdcb4376f4e581664cbd454de4380c))
* **exec:** COPY takes a RECORD_DELIMITER other than a line feed ([#1112](https://github.com/yusukensanta/snowmock/issues/1112)) ([5063a7e](https://github.com/yusukensanta/snowmock/commit/5063a7e41824526487cf4357cc59237b476b5d68))
* **exec:** COPY takes ESCAPE, and any ESCAPE_UNENCLOSED_FIELD ([#1119](https://github.com/yusukensanta/snowmock/issues/1119)) ([16a6d35](https://github.com/yusukensanta/snowmock/commit/16a6d356a6332a1736d79bc975554cb7add32272))
* **exec:** read timestamp columns that a file has in 128 bits ([#1131](https://github.com/yusukensanta/snowmock/issues/1131)) ([c2eab08](https://github.com/yusukensanta/snowmock/commit/c2eab08cd5bc6b82f0549b5ed1c825e0cf1b2969))
* **exec:** TO_CHAR of a FLOAT with a number format ([#1105](https://github.com/yusukensanta/snowmock/issues/1105)) ([5e88602](https://github.com/yusukensanta/snowmock/commit/5e8860203dea69b0f7b2e88dbf20b7af39fcb0b8))
* **exec:** unload CSV and JSON with zstd, bz2, brotli and deflate ([#1125](https://github.com/yusukensanta/snowmock/issues/1125)) ([4802385](https://github.com/yusukensanta/snowmock/commit/480238547879cb375b51f7891196c638681699f7))
* **service:** future grants on functions and procedures ([#1138](https://github.com/yusukensanta/snowmock/issues/1138)) ([c083996](https://github.com/yusukensanta/snowmock/commit/c083996d1e9d5fcfd901ad8afa194d76486b4dc9))
* **service:** grants on functions and procedures ([#1132](https://github.com/yusukensanta/snowmock/issues/1132)) ([e24b25a](https://github.com/yusukensanta/snowmock/commit/e24b25a9849d92e6225d72f7dc962e374f71faa7))
* **service:** privileges granted to users ([#1144](https://github.com/yusukensanta/snowmock/issues/1144)) ([b49e311](https://github.com/yusukensanta/snowmock/commit/b49e31163157cc674c96ab892fddecfe039adb7a))


### Bug Fixes

* **catalog:** leave a grant of an unknown kind of grantee alone ([#1147](https://github.com/yusukensanta/snowmock/issues/1147)) ([1b1ce50](https://github.com/yusukensanta/snowmock/commit/1b1ce50d09e3ca43efe9d614aacb138e07f894e3))
* **exec:** a string function has its length in a recursive step too ([#1142](https://github.com/yusukensanta/snowmock/issues/1142)) ([7b5e1fb](https://github.com/yusukensanta/snowmock/commit/7b5e1fbea4a938b04b7f9a3f402c827b6bdcbb51))
* **exec:** an error instead of a panic for more than 2 GB of values in a batch ([#1100](https://github.com/yusukensanta/snowmock/issues/1100)) ([a99d523](https://github.com/yusukensanta/snowmock/commit/a99d5230d209159d97ca2b36784b8a3de6fadfa7))
* **exec:** in a small join tree a key that can fail comes after the other joins ([#1104](https://github.com/yusukensanta/snowmock/issues/1104)) ([0830e01](https://github.com/yusukensanta/snowmock/commit/0830e01e39e8fb1e5cf75ab705ac2d26fcf6914b))
* **exec:** lengths of a VALUES column of constants ([#1134](https://github.com/yusukensanta/snowmock/issues/1134)) ([fbd8109](https://github.com/yusukensanta/snowmock/commit/fbd81090fecfe10a44aa7c6a7017906b38d46cda))
* **exec:** main compiles again ([#1145](https://github.com/yusukensanta/snowmock/issues/1145)) ([cc3ef64](https://github.com/yusukensanta/snowmock/commit/cc3ef64863e75210c382630d977ed8cb55fa27d7))
* **exec:** read a constant string of a CTAS list as JSON ([#1120](https://github.com/yusukensanta/snowmock/issues/1120)) ([808c606](https://github.com/yusukensanta/snowmock/commit/808c60676ae296908b03facf84050df876a813d6))
* **exec:** STDDEV of a NUMBER is the root of its rounded variance ([#1129](https://github.com/yusukensanta/snowmock/issues/1129)) ([4b3c4a1](https://github.com/yusukensanta/snowmock/commit/4b3c4a19990292d1895cbcf577b9b9ca78bbc957))
* **service:** a dropped stage loses its files and can't be undropped ([#1133](https://github.com/yusukensanta/snowmock/issues/1133)) ([cebf7a2](https://github.com/yusukensanta/snowmock/commit/cebf7a2fd15247c9a30a34e27d3aa685662ff0c3))
* **service:** SET from a query with no rows makes every variable NULL ([#1123](https://github.com/yusukensanta/snowmock/issues/1123)) ([31aaef0](https://github.com/yusukensanta/snowmock/commit/31aaef03aad20ee40d9db80c0d982f7f6413d0be))
* **sql:** a * beside a column it gives, over several subqueries or a nested * ([#1124](https://github.com/yusukensanta/snowmock/issues/1124)) ([1e8460d](https://github.com/yusukensanta/snowmock/commit/1e8460d8909bc6c8114295094ed0d860c2e7f183))
* **sql:** a column a recursive step only copies keeps the anchor type ([#1117](https://github.com/yusukensanta/snowmock/issues/1117)) ([184a6f7](https://github.com/yusukensanta/snowmock/commit/184a6f7f5bb0729c9a3c738fea253871b01df73a))
* **sql:** a CTAS column list can mix names with and without types ([#1108](https://github.com/yusukensanta/snowmock/issues/1108)) ([8d1b6cc](https://github.com/yusukensanta/snowmock/commit/8d1b6cc7a53d8108b8fe0ae2e2fe5e600a968092))
* **storage:** a PUT that is cut leaves no file with another file's size and MD5 ([#1102](https://github.com/yusukensanta/snowmock/issues/1102)) ([3514ced](https://github.com/yusukensanta/snowmock/commit/3514cedd4815402eee3a5fdf01d947f973ab4a54))


### Performance Improvements

* **exec:** conditions with a format or a time zone drop rows below a join ([#1103](https://github.com/yusukensanta/snowmock/issues/1103)) ([107e989](https://github.com/yusukensanta/snowmock/commit/107e98936ecc1db3a02c58012c2f4a4150dd06c9))

## [0.17.0](https://github.com/yusukensanta/snowmock/compare/v0.16.0...v0.17.0) (2026-12-27)


### Features

* **catalog:** list materialized, dynamic and event tables in INFORMATION_SCHEMA.TABLES ([#1093](https://github.com/yusukensanta/snowmock/issues/1093)) ([4761272](https://github.com/yusukensanta/snowmock/commit/4761272f78ec42c928891958eca938afe3e079cc))
* **exec:** compute a WITH query with new values once ([#1056](https://github.com/yusukensanta/snowmock/issues/1056)) ([aeca9a6](https://github.com/yusukensanta/snowmock/commit/aeca9a68378f38880b4322fcb6e940f4e7df65e2))
* **exec:** load staged files compressed with zstd, bz2, brotli and deflate ([#1064](https://github.com/yusukensanta/snowmock/issues/1064)) ([2242f49](https://github.com/yusukensanta/snowmock/commit/2242f493f6a607e0fd3c5406529d357e45927aa2))
* **server:** stop on SIGTERM without waiting for slow statements ([#1072](https://github.com/yusukensanta/snowmock/issues/1072)) ([48aebd0](https://github.com/yusukensanta/snowmock/commit/48aebd08645a007fc9bc891e34d93e0b36236b2d))
* **service:** 002057 and 002334 for a view whose table changed ([#1073](https://github.com/yusukensanta/snowmock/issues/1073)) ([f59b41c](https://github.com/yusukensanta/snowmock/commit/f59b41c2379c6cb203fd6a00434fdd644e8cb23b))
* **service:** clone tasks, streams and tags with their schema ([#1062](https://github.com/yusukensanta/snowmock/issues/1062)) ([da8a3ea](https://github.com/yusukensanta/snowmock/commit/da8a3ea6a4943df8b41fbde4485b810ecec79dfa))
* **service:** COPY takes a file format by its name alone ([#1078](https://github.com/yusukensanta/snowmock/issues/1078)) ([877a6d2](https://github.com/yusukensanta/snowmock/commit/877a6d2970a0f5a0a737bc652d3f5add858c166c))
* **service:** CURRENT_SCHEMAS with a schema name that needs quotes ([#1074](https://github.com/yusukensanta/snowmock/issues/1074)) ([f7c7cb3](https://github.com/yusukensanta/snowmock/commit/f7c7cb3ec38fe0903cad65b97bac44957d8bef89))
* **service:** keep CHANGE_TRACKING and ENABLE_SCHEMA_EVOLUTION of a table ([#1085](https://github.com/yusukensanta/snowmock/issues/1085)) ([40eab65](https://github.com/yusukensanta/snowmock/commit/40eab65469ce950779d09710b973a48035f64d76))
* **sql:** {*} as OBJECT_CONSTRUCT(*) ([#1059](https://github.com/yusukensanta/snowmock/issues/1059)) ([8f06603](https://github.com/yusukensanta/snowmock/commit/8f066034b752f76fabae89608481c579d9e8e16c))
* **sql:** TABLE(GETNEXTVAL) as the source of a MERGE that only changes rows ([#1060](https://github.com/yusukensanta/snowmock/issues/1060)) ([431e791](https://github.com/yusukensanta/snowmock/commit/431e79121f1346dcf054591cc1427ea8db44f83f))


### Bug Fixes

* **exec:** || of numbers, dates and times is one call and has the limit ([#1067](https://github.com/yusukensanta/snowmock/issues/1067)) ([40b7358](https://github.com/yusukensanta/snowmock/commit/40b73585fd3c1d91a0dcc12d39859ab463d36da1))
* **exec:** a LATERAL reads an outer column in a subquery of its FROM or in a CTE ([#1047](https://github.com/yusukensanta/snowmock/issues/1047)) ([7c5767a](https://github.com/yusukensanta/snowmock/commit/7c5767a18f83706eedb93531dd290d62f88be023))
* **exec:** a short column list after an alias renames the first columns ([#1080](https://github.com/yusukensanta/snowmock/issues/1080)) ([b3a1a6d](https://github.com/yusukensanta/snowmock/commit/b3a1a6d8327be162a7cd213c0284668af8a75629))
* **exec:** GREATEST and LEAST with a written NULL convert no text ([#1090](https://github.com/yusukensanta/snowmock/issues/1090)) ([3bfd902](https://github.com/yusukensanta/snowmock/commit/3bfd90226e69bbbd9380bc73791e788e372d63b9))
* **exec:** refuse a computed ROUND or TRUNC place that is too far ([#1095](https://github.com/yusukensanta/snowmock/issues/1095)) ([1f8cf61](https://github.com/yusukensanta/snowmock/commit/1f8cf61b82f58a60b933c1ed95ea89e11393e50d))
* **service:** a variable in FROM TABLE(:t) that holds no name fails as on Snowflake ([#1075](https://github.com/yusukensanta/snowmock/issues/1075)) ([9027627](https://github.com/yusukensanta/snowmock/commit/9027627e59417b57fae6489809de24941ba2a1d2))
* **service:** a variable of a block is no argument of a procedure in a FROM ([#1057](https://github.com/yusukensanta/snowmock/issues/1057)) ([dfc4f41](https://github.com/yusukensanta/snowmock/commit/dfc4f41ae014c2c9eb1ad37b664ffe2a3a5c3f4d))
* **service:** commit a table's rows and its load history together ([#1092](https://github.com/yusukensanta/snowmock/issues/1092)) ([160be33](https://github.com/yusukensanta/snowmock/commit/160be335c65e1ceec819f1a9780229c6834579a1))
* **service:** leave temporary objects out of CREATE SCHEMA and DATABASE CLONE ([#1051](https://github.com/yusukensanta/snowmock/issues/1051)) ([acb0307](https://github.com/yusukensanta/snowmock/commit/acb0307c94a940c7ac8e8e43c887ceb7d7678ec9))
* **sql:** a BEGIN … END body without $$ is not split at its semicolons ([#1054](https://github.com/yusukensanta/snowmock/issues/1054)) ([3e13916](https://github.com/yusukensanta/snowmock/commit/3e139162de8717e14d0ec9f076afe958c2a9d3ad))
* **sql:** sort a SELECT DISTINCT by an expression of what it selects ([#1065](https://github.com/yusukensanta/snowmock/issues/1065)) ([94dc482](https://github.com/yusukensanta/snowmock/commit/94dc482f0df6e44ceb9319d05bbffa799cd7db4d))


### Performance Improvements

* **exec:** no join by a key of few values first where the engine has a better order ([#1077](https://github.com/yusukensanta/snowmock/issues/1077)) ([e6f2399](https://github.com/yusukensanta/snowmock/commit/e6f2399c87838d90e90b2904f6dfe0dbff17454a))
* **exec:** plan a long chain of arithmetic as one call ([#1055](https://github.com/yusukensanta/snowmock/issues/1055)) ([a367311](https://github.com/yusukensanta/snowmock/commit/a367311c297c1b857e4a6bd4815b5e1080b09045))
* **exec:** plan a long chain of FLOATs as one call ([#1061](https://github.com/yusukensanta/snowmock/issues/1061)) ([149627e](https://github.com/yusukensanta/snowmock/commit/149627e1f91fc517e130437d13618708fb1712ea))
* **service:** remember that a view still gives its columns ([#1097](https://github.com/yusukensanta/snowmock/issues/1097)) ([ce22e49](https://github.com/yusukensanta/snowmock/commit/ce22e4956341e297cbc3fd298a0e044c3b54e7cf))

## [0.16.0](https://github.com/yusukensanta/snowmock/compare/v0.15.0...v0.16.0) (2026-12-27)


### Features

* **catalog:** DATA_RETENTION_TIME_IN_DAYS of databases and schemas ([fd53f34](https://github.com/yusukensanta/snowmock/commit/fd53f3478619646576d679fdbc0fc39519ede3bc))
* **exec:** a LATERAL over a table with the outer row in its SELECT list ([fd53f34](https://github.com/yusukensanta/snowmock/commit/fd53f3478619646576d679fdbc0fc39519ede3bc))
* **exec:** add SYSTEM$TYPEOF ([df7a37a](https://github.com/yusukensanta/snowmock/commit/df7a37a8213b2243d79a254a3f10485a6949e9c6))
* **exec:** EXISTS and IN over the outer row with an ORDER BY or a UNION ([fd53f34](https://github.com/yusukensanta/snowmock/commit/fd53f3478619646576d679fdbc0fc39519ede3bc))
* **exec:** infer the schema of CSV and JSON files ([df7a37a](https://github.com/yusukensanta/snowmock/commit/df7a37a8213b2243d79a254a3f10485a6949e9c6))
* **exec:** read a TIMESTAMP_TZ as text in ||, LIKE and functions of text ([fd53f34](https://github.com/yusukensanta/snowmock/commit/fd53f3478619646576d679fdbc0fc39519ede3bc))
* **exec:** subqueries in the ON of a left or right join ([fd53f34](https://github.com/yusukensanta/snowmock/commit/fd53f3478619646576d679fdbc0fc39519ede3bc))
* **exec:** the default of LAG and LEAD over a TIMESTAMP_TZ ([fd53f34](https://github.com/yusukensanta/snowmock/commit/fd53f3478619646576d679fdbc0fc39519ede3bc))
* **server:** answer a driver that asks for an old result by its id ([fd53f34](https://github.com/yusukensanta/snowmock/commit/fd53f3478619646576d679fdbc0fc39519ede3bc))
* **server:** serve the REST API that snow object create uses ([fd53f34](https://github.com/yusukensanta/snowmock/commit/fd53f3478619646576d679fdbc0fc39519ede3bc))
* **service:** a table by a text or a variable in FROM TABLE(…) ([fd53f34](https://github.com/yusukensanta/snowmock/commit/fd53f3478619646576d679fdbc0fc39519ede3bc))
* **service:** CALL IDENTIFIER(…)() and CALL db..p() ([fd53f34](https://github.com/yusukensanta/snowmock/commit/fd53f3478619646576d679fdbc0fc39519ede3bc))
* **service:** COPY INTO &lt;table&gt; takes RETURN_FAILED_ONLY, SIZE_LIMIT and LOAD_UNCERTAIN_FILES ([#1053](https://github.com/yusukensanta/snowmock/issues/1053)) ([9907676](https://github.com/yusukensanta/snowmock/commit/9907676c2bcfeec36b1788885dfeaf51545bb5f6))
* **service:** DATE, TIME, BINARY and untyped NULL binds ([fd53f34](https://github.com/yusukensanta/snowmock/commit/fd53f3478619646576d679fdbc0fc39519ede3bc))
* **service:** FOR over an array or an object in Snowflake Scripting ([fd53f34](https://github.com/yusukensanta/snowmock/commit/fd53f3478619646576d679fdbc0fc39519ede3bc))
* **service:** GET_DDL keeps a written CLUSTER BY LINEAR ([fd53f34](https://github.com/yusukensanta/snowmock/commit/fd53f3478619646576d679fdbc0fc39519ede3bc))
* **service:** GET_DDL of functions and procedures ([fd53f34](https://github.com/yusukensanta/snowmock/commit/fd53f3478619646576d679fdbc0fc39519ede3bc))
* **service:** GET_DDL of streams, tasks and pipes ([fd53f34](https://github.com/yusukensanta/snowmock/commit/fd53f3478619646576d679fdbc0fc39519ede3bc))
* **service:** INFER_SCHEMA over CSV files with different columns ([fd53f34](https://github.com/yusukensanta/snowmock/commit/fd53f3478619646576d679fdbc0fc39519ede3bc))
* **service:** LET without a type from a row's value ([fd53f34](https://github.com/yusukensanta/snowmock/commit/fd53f3478619646576d679fdbc0fc39519ede3bc))
* **service:** PIVOT over the values of floats, times, timestamps and binary ([fd53f34](https://github.com/yusukensanta/snowmock/commit/fd53f3478619646576d679fdbc0fc39519ede3bc))
* **service:** Snowflake's columns in SHOW TASKS and DESCRIBE TASK, and checks of predecessors ([#1048](https://github.com/yusukensanta/snowmock/issues/1048)) ([8bd076f](https://github.com/yusukensanta/snowmock/commit/8bd076f5a10ba8048a3a7a9d10c3fcb45c56b3c0))
* **service:** WITH … AS PROCEDURE … CALL ([fd53f34](https://github.com/yusukensanta/snowmock/commit/fd53f3478619646576d679fdbc0fc39519ede3bc))
* **sql:** a scalar subquery in a VALUES list of one row ([fd53f34](https://github.com/yusukensanta/snowmock/commit/fd53f3478619646576d679fdbc0fc39519ede3bc))
* **sql:** a task's body can be a block without $$ ([fd53f34](https://github.com/yusukensanta/snowmock/commit/fd53f3478619646576d679fdbc0fc39519ede3bc))
* **sql:** expressions as the values of a PIVOT ([fd53f34](https://github.com/yusukensanta/snowmock/commit/fd53f3478619646576d679fdbc0fc39519ede3bc))
* **sql:** PIVOT over ANY ordered by another column ([fd53f34](https://github.com/yusukensanta/snowmock/commit/fd53f3478619646576d679fdbc0fc39519ede3bc))
* **sql:** PIVOT takes the other aggregates of one argument ([fd53f34](https://github.com/yusukensanta/snowmock/commit/fd53f3478619646576d679fdbc0fc39519ede3bc))
* **sql:** SAMPLE after TABLE(...) ([#1050](https://github.com/yusukensanta/snowmock/issues/1050)) ([5f25ffe](https://github.com/yusukensanta/snowmock/commit/5f25ffea2df4f4253a4f2e7b9ac2e1e9c284041b))
* **sql:** the other names of aggregates ([fd53f34](https://github.com/yusukensanta/snowmock/commit/fd53f3478619646576d679fdbc0fc39519ede3bc))


### Bug Fixes

* **exec:** compare a TIMESTAMP_TZ with other types in NULLIF ([df7a37a](https://github.com/yusukensanta/snowmock/commit/df7a37a8213b2243d79a254a3f10485a6949e9c6))
* **exec:** convert mixed types in conditionals, LAG and LEAD as Snowflake does ([df7a37a](https://github.com/yusukensanta/snowmock/commit/df7a37a8213b2243d79a254a3f10485a6949e9c6))
* **exec:** COUNT(DISTINCT a, b) counts the instant of a TIMESTAMP_TZ ([fd53f34](https://github.com/yusukensanta/snowmock/commit/fd53f3478619646576d679fdbc0fc39519ede3bc))
* **exec:** EXISTS and IN over the outer row with a LIMIT are refused as on Snowflake ([fd53f34](https://github.com/yusukensanta/snowmock/commit/fd53f3478619646576d679fdbc0fc39519ede3bc))
* **exec:** give a FLOAT column for a decimal beside a FLOAT in a set operation or VALUES list ([df7a37a](https://github.com/yusukensanta/snowmock/commit/df7a37a8213b2243d79a254a3f10485a6949e9c6))
* **exec:** give a TIMESTAMP_TZ for a set operation that has one ([fd53f34](https://github.com/yusukensanta/snowmock/commit/fd53f3478619646576d679fdbc0fc39519ede3bc))
* **exec:** keep the scale of a TIMESTAMP_TZ key of ROLLUP and CUBE ([fd53f34](https://github.com/yusukensanta/snowmock/commit/fd53f3478619646576d679fdbc0fc39519ede3bc))
* **exec:** MEDIAN of a date or a timestamp is 001010 ([fd53f34](https://github.com/yusukensanta/snowmock/commit/fd53f3478619646576d679fdbc0fc39519ede3bc))
* **exec:** name the range in the error for a timestamp out of it ([fd53f34](https://github.com/yusukensanta/snowmock/commit/fd53f3478619646576d679fdbc0fc39519ede3bc))
* **exec:** NVL of two NULLs without a type has none ([fd53f34](https://github.com/yusukensanta/snowmock/commit/fd53f3478619646576d679fdbc0fc39519ede3bc))
* **exec:** plan what reads a set operation for its TIMESTAMP_TZ ([fd53f34](https://github.com/yusukensanta/snowmock/commit/fd53f3478619646576d679fdbc0fc39519ede3bc))
* **exec:** read a Parquet wall clock into TIMESTAMP_LTZ as a cast does ([df7a37a](https://github.com/yusukensanta/snowmock/commit/df7a37a8213b2243d79a254a3f10485a6949e9c6))
* **exec:** REGEXP functions are NULL for a NULL argument beside a bad position ([fd53f34](https://github.com/yusukensanta/snowmock/commit/fd53f3478619646576d679fdbc0fc39519ede3bc))
* **server:** take statements of up to 64 MB ([df7a37a](https://github.com/yusukensanta/snowmock/commit/df7a37a8213b2243d79a254a3f10485a6949e9c6))
* **service:** a DEFAULT of a timestamp type needs a scale that the column takes ([fd53f34](https://github.com/yusukensanta/snowmock/commit/fd53f3478619646576d679fdbc0fc39519ede3bc))
* **service:** ALTER TASK changes the predecessors, the condition and the body ([fd53f34](https://github.com/yusukensanta/snowmock/commit/fd53f3478619646576d679fdbc0fc39519ede3bc))
* **service:** check the file format that a stage names ([df7a37a](https://github.com/yusukensanta/snowmock/commit/df7a37a8213b2243d79a254a3f10485a6949e9c6))
* **service:** GET_DDL of a stage fails as on Snowflake ([fd53f34](https://github.com/yusukensanta/snowmock/commit/fd53f3478619646576d679fdbc0fc39519ede3bc))
* **service:** keep a TEMPORARY view to its session ([df7a37a](https://github.com/yusukensanta/snowmock/commit/df7a37a8213b2243d79a254a3f10485a6949e9c6))
* **service:** PIVOT names a column of FLOAT zeros by the first one ([fd53f34](https://github.com/yusukensanta/snowmock/commit/fd53f3478619646576d679fdbc0fc39519ede3bc))
* **service:** read what v0.14.13 stored of functions and procedures ([df7a37a](https://github.com/yusukensanta/snowmock/commit/df7a37a8213b2243d79a254a3f10485a6949e9c6))
* **service:** refuse a DEFAULT whose type a date or time column doesn't take ([fd53f34](https://github.com/yusukensanta/snowmock/commit/fd53f3478619646576d679fdbc0fc39519ede3bc))
* **service:** take a stage path as it is written ([fd53f34](https://github.com/yusukensanta/snowmock/commit/fd53f3478619646576d679fdbc0fc39519ede3bc))
* **service:** the type of a DEFAULT is checked on number, boolean and string columns ([fd53f34](https://github.com/yusukensanta/snowmock/commit/fd53f3478619646576d679fdbc0fc39519ede3bc))
* **service:** write LAST_QUERY_ID() as the default of a column ([fd53f34](https://github.com/yusukensanta/snowmock/commit/fd53f3478619646576d679fdbc0fc39519ede3bc))
* **sql:** a column beside a wildcard over a source with a column list after its alias ([fd53f34](https://github.com/yusukensanta/snowmock/commit/fd53f3478619646576d679fdbc0fc39519ede3bc))
* **sql:** a column beside a wildcard over a WITH query with a column list ([fd53f34](https://github.com/yusukensanta/snowmock/commit/fd53f3478619646576d679fdbc0fc39519ede3bc))
* **sql:** a sampled table keeps its full name where it is the only table ([fd53f34](https://github.com/yusukensanta/snowmock/commit/fd53f3478619646576d679fdbc0fc39519ede3bc))
* **sql:** a table function's body that starts with a query in brackets ([fd53f34](https://github.com/yusukensanta/snowmock/commit/fd53f3478619646576d679fdbc0fc39519ede3bc))
* **sql:** don't let a stage path hide the rest of a statement from the checks ([df7a37a](https://github.com/yusukensanta/snowmock/commit/df7a37a8213b2243d79a254a3f10485a6949e9c6))
* **sql:** refuse a percentile that is not a written constant ([#1052](https://github.com/yusukensanta/snowmock/issues/1052)) ([50cbe25](https://github.com/yusukensanta/snowmock/commit/50cbe25d135b10cd51a128ca5fbe93fe0ba918e8))
* **sql:** refuse the options of CREATE and ALTER that aren't kept ([fd53f34](https://github.com/yusukensanta/snowmock/commit/fd53f3478619646576d679fdbc0fc39519ede3bc))


### Performance Improvements

* **exec:** FLATTEN builds only the columns that are read ([fd53f34](https://github.com/yusukensanta/snowmock/commit/fd53f3478619646576d679fdbc0fc39519ede3bc))
* **service:** append to a text in place and convert returned tables in batches ([fd53f34](https://github.com/yusukensanta/snowmock/commit/fd53f3478619646576d679fdbc0fc39519ede3bc))

## [0.15.0](https://github.com/yusukensanta/snowmock/compare/v0.14.13...v0.15.0) (2026-12-27)


### ⚠ BREAKING CHANGES

* **server:** remove --strict, which did nothing
* **exec:** the server refuses the argument --strict, which never had an effect

### Features

* **catalog:** AUTOINCREMENT and IDENTITY columns in INSERT and COPY INTO ([#430](https://github.com/yusukensanta/snowmock/issues/430)) ([a266453](https://github.com/yusukensanta/snowmock/commit/a266453247ff0e09072ca42738d62022770c2555))
* **catalog:** INFORMATION_SCHEMA views DATABASES, SEQUENCES, STAGES, FILE_FORMATS and FUNCTIONS ([#437](https://github.com/yusukensanta/snowmock/issues/437)) ([39a4f8b](https://github.com/yusukensanta/snowmock/commit/39a4f8bd2e8833a6ef5dc15fd5e80346e26bae84))
* **catalog:** INFORMATION_SCHEMA views TABLES, COLUMNS, SCHEMATA and VIEWS ([#415](https://github.com/yusukensanta/snowmock/issues/415)) ([70fcb54](https://github.com/yusukensanta/snowmock/commit/70fcb542cdbf78672cb8bc2ce5b2e20a323440ac))
* **catalog:** sequences and INFORMATION_SCHEMA as recorded on Snowflake ([#446](https://github.com/yusukensanta/snowmock/issues/446)) ([f878f2e](https://github.com/yusukensanta/snowmock/commit/f878f2e2034bba9e99f03bddcdf1059673af2dfa))
* **catalog:** sequences hand out values: NEXTVAL in queries, INSERT and column defaults ([#423](https://github.com/yusukensanta/snowmock/issues/423)) ([3cf236c](https://github.com/yusukensanta/snowmock/commit/3cf236c50743d69e6f4a197c6b60ac815ff6b81d))
* **catalog:** SHOW USER FUNCTIONS and SHOW USER PROCEDURES ([#542](https://github.com/yusukensanta/snowmock/issues/542)) ([11b2e95](https://github.com/yusukensanta/snowmock/commit/11b2e958a1a81ae3ce7e1660b9d45c7f4cbd9f56))
* **exec:** add and subtract an INTERVAL as Snowflake does ([#541](https://github.com/yusukensanta/snowmock/issues/541)) ([6aa4fe9](https://github.com/yusukensanta/snowmock/commit/6aa4fe919c4397763eb1a2c61b5f5d1a57a47a67))
* **exec:** ANY_VALUE of a VARIANT, OBJECT or ARRAY ([aff0cab](https://github.com/yusukensanta/snowmock/commit/aff0cab77c99b91ba956ecc9c64b5d753b97b298))
* **exec:** APPROX_COUNT_DISTINCT, BIT aggregates, SKEW, KURTOSIS and GROUPING_ID ([e525a25](https://github.com/yusukensanta/snowmock/commit/e525a25c7a29169e852373ab57124f4683d10bc5))
* **exec:** ARRAY_CONSTRUCT, OBJECT_CONSTRUCT, ARRAY_AGG, TYPEOF, IS_ checks and TRY_PARSE_JSON ([#434](https://github.com/yusukensanta/snowmock/issues/434)) ([d2f893c](https://github.com/yusukensanta/snowmock/commit/d2f893cd813c50263d19b6bd94610520de441eb3))
* **exec:** compare the difference of two timestamps with an INTERVAL ([5d27a53](https://github.com/yusukensanta/snowmock/commit/5d27a53146825d36554ba6574f4a08c50b5d8d20))
* **exec:** conditionals take a TIMESTAMP_TZ beside other dates and strings ([fde7a1b](https://github.com/yusukensanta/snowmock/commit/fde7a1b85b05528b40326402001a239df313979c))
* **exec:** CONVERT_TIMEZONE and conversions from TIMESTAMP_TZ ([#554](https://github.com/yusukensanta/snowmock/issues/554)) ([5dbf2b4](https://github.com/yusukensanta/snowmock/commit/5dbf2b49679a20f5b83032f5d5597ffd6e66f6df))
* **exec:** COUNT(DISTINCT a, b) ([9fea358](https://github.com/yusukensanta/snowmock/commit/9fea358b801cab96feb5f818309217e4ac74dc8c))
* **exec:** DATEADD and DATEDIFF with their other names ([#516](https://github.com/yusukensanta/snowmock/issues/516)) ([2b48399](https://github.com/yusukensanta/snowmock/commit/2b4839947343af76365d991a737dc3e32ebc8937))
* **exec:** dates, times, timestamps and binary in a VARIANT ([#487](https://github.com/yusukensanta/snowmock/issues/487)) ([80e68f1](https://github.com/yusukensanta/snowmock/commit/80e68f1b991a72569a5975520b74889e3283f352))
* **exec:** dates, times, timestamps and bytes of Parquet values keep their types ([#509](https://github.com/yusukensanta/snowmock/issues/509)) ([d2bb8f2](https://github.com/yusukensanta/snowmock/commit/d2bb8f25935f1dfe00107ee8133778f6be47df8c))
* **exec:** DIV0, DIV0NULL, ZEROIFNULL, NULLIFZERO, SQUARE and MOD ([#578](https://github.com/yusukensanta/snowmock/issues/578)) ([d37a2c6](https://github.com/yusukensanta/snowmock/commit/d37a2c67212dfa5daa5f9357d59569e9fcb75981))
* **exec:** EQUAL_NULL, BOOLAND, BOOLOR, BOOLXOR and BOOLNOT ([5d27a53](https://github.com/yusukensanta/snowmock/commit/5d27a53146825d36554ba6574f4a08c50b5d8d20))
* **exec:** FILTER, TRANSFORM and REDUCE ([5d27a53](https://github.com/yusukensanta/snowmock/commit/5d27a53146825d36554ba6574f4a08c50b5d8d20))
* **exec:** FLATTEN and LATERAL FLATTEN ([#438](https://github.com/yusukensanta/snowmock/issues/438)) ([da9c41c](https://github.com/yusukensanta/snowmock/commit/da9c41c13ad18f50c4b32f6eb8795095cafad2c1))
* **exec:** GREATEST, LEAST, ROLLUP and CUBE of VARIANTs ([#513](https://github.com/yusukensanta/snowmock/issues/513)) ([2c6941d](https://github.com/yusukensanta/snowmock/commit/2c6941d52355720c315e7342e184e615fd98921e))
* **exec:** hashes, hex, base64, TO_BINARY, SPACE, INSERT, SOUNDEX and CHAR ([#511](https://github.com/yusukensanta/snowmock/issues/511)) ([7a87370](https://github.com/yusukensanta/snowmock/commit/7a87370a99fdcd2db7c5cb444eed1ba24b8c7fb0))
* **exec:** LAST_DAY, ADD_MONTHS, the FROM_PARTS functions and the other calendar functions ([e525a25](https://github.com/yusukensanta/snowmock/commit/e525a25c7a29169e852373ab57124f4683d10bc5))
* **exec:** LISTAGG, MAX_BY, MODE and other aggregates, RATIO_TO_REPORT and the conditional events ([#589](https://github.com/yusukensanta/snowmock/issues/589)) ([4548174](https://github.com/yusukensanta/snowmock/commit/45481745394ca413dffd4d6ef4a15ddf1751cb63))
* **exec:** number formats of TO_NUMBER and TO_DOUBLE ([e525a25](https://github.com/yusukensanta/snowmock/commit/e525a25c7a29169e852373ab57124f4683d10bc5))
* **exec:** output formats in COPY INTO &lt;location&gt;, and the binary formats ([#549](https://github.com/yusukensanta/snowmock/issues/549)) ([17bc723](https://github.com/yusukensanta/snowmock/commit/17bc7237c24fd46e11b8a5064b7a0429e5f303d3))
* **exec:** PARSE_IP ([2a920d5](https://github.com/yusukensanta/snowmock/commit/2a920d5d63466be7eb00020db97953ebe64536d7))
* **exec:** PARSE_URL ([2015390](https://github.com/yusukensanta/snowmock/commit/2015390aa61af023949e78275b8279be91980bdd))
* **exec:** path access into VARIANT values, GET, GET_PATH and comparison with scalars ([#424](https://github.com/yusukensanta/snowmock/issues/424)) ([e347e08](https://github.com/yusukensanta/snowmock/commit/e347e0858bd44e974d89ea30e1593413976b6ebd))
* **exec:** read the dates and timestamps that Snowflake detects ([#450](https://github.com/yusukensanta/snowmock/issues/450)) ([df244d8](https://github.com/yusukensanta/snowmock/commit/df244d8b55fa06c4a76b62dccae364bf14df6bfc))
* **exec:** REGEXP_SUBSTR, STARTSWITH, ENDSWITH, CONTAINS and EDITDISTANCE ([#586](https://github.com/yusukensanta/snowmock/issues/586)) ([28ebb66](https://github.com/yusukensanta/snowmock/commit/28ebb6610d7ea976c2305c4898886997b9c3ef57))
* **exec:** Snowflake's format strings in TO_CHAR, TO_DATE, TO_TIME and TO_TIMESTAMP ([#459](https://github.com/yusukensanta/snowmock/issues/459)) ([ebfb0fd](https://github.com/yusukensanta/snowmock/commit/ebfb0fda1cd1a6f2c2b5300529cc20f022ea9de4))
* **exec:** SPLIT_TO_TABLE, AS_NUMBER and the zone of a TIMESTAMP_LTZ in a VARIANT ([#532](https://github.com/yusukensanta/snowmock/issues/532)) ([5a85dfd](https://github.com/yusukensanta/snowmock/commit/5a85dfdb1dbd0fb99dcb803c8ef409a1694a16d9))
* **exec:** table columns of type TIMESTAMP_TZ hold data ([656c3c2](https://github.com/yusukensanta/snowmock/commit/656c3c25e12a293545b5a1943c17fbe3f7942373))
* **exec:** the *_INPUT_FORMAT and *_OUTPUT_FORMAT parameters of a session ([#492](https://github.com/yusukensanta/snowmock/issues/492)) ([bb5aa6c](https://github.com/yusukensanta/snowmock/commit/bb5aa6c9694a1dd068a28359d1a422bfbffa48d7))
* **exec:** the BIT functions and WIDTH_BUCKET ([#596](https://github.com/yusukensanta/snowmock/issues/596)) ([e7c9d7b](https://github.com/yusukensanta/snowmock/commit/e7c9d7b6a4c44e91c68b6fd14e8a4d2719e43d4f))
* **exec:** TIME_SLICE ([e525a25](https://github.com/yusukensanta/snowmock/commit/e525a25c7a29169e852373ab57124f4683d10bc5))
* **exec:** TO_BOOLEAN, TRY_TO_BOOLEAN and UUID_STRING ([#592](https://github.com/yusukensanta/snowmock/issues/592)) ([518aee8](https://github.com/yusukensanta/snowmock/commit/518aee80f7c8bfe826d25ea3acdd26662d51800d))
* **exec:** TO_CHAR of a NUMBER with a format ([0e2e24a](https://github.com/yusukensanta/snowmock/commit/0e2e24a8a45076bc6c8190cc3cc5b839ea55b487))
* **exec:** TO_NUMBER, TO_DECIMAL, TO_DOUBLE and their TRY_ forms ([e525a25](https://github.com/yusukensanta/snowmock/commit/e525a25c7a29169e852373ab57124f4683d10bc5))
* **exec:** UNICODE, RTRIMMED_LENGTH, JAROWINKLER_SIMILARITY and HAVERSINE ([5d27a53](https://github.com/yusukensanta/snowmock/commit/5d27a53146825d36554ba6574f4a08c50b5d8d20))
* **exec:** VARIANT, OBJECT and ARRAY columns, PARSE_JSON, TO_JSON and casts ([#414](https://github.com/yusukensanta/snowmock/issues/414)) ([bd82dc5](https://github.com/yusukensanta/snowmock/commit/bd82dc5a5b281fdf6be99f63fb9ebdbaef043cc4))
* **exec:** VARIANT, OBJECT and ARRAY values as recorded on Snowflake ([#464](https://github.com/yusukensanta/snowmock/issues/464)) ([415f2ff](https://github.com/yusukensanta/snowmock/commit/415f2ff4024734cf9b36a2bc14130949fa26be19))
* GENERATOR, SEQ, UNIFORM, RANDSTR and NORMAL, LAST_QUERY_ID and RESULT_SCAN ([2e522f7](https://github.com/yusukensanta/snowmock/commit/2e522f7b51b3d5c4facb0b6f127dae184063343c))
* **scripts:** script that records Snowflake's answers for the next features ([#402](https://github.com/yusukensanta/snowmock/issues/402)) ([e504d68](https://github.com/yusukensanta/snowmock/commit/e504d685b1598c430facac3888b398228cb3e841))
* **server:** answer the status of a statement sent asynchronously ([2a920d5](https://github.com/yusukensanta/snowmock/commit/2a920d5d63466be7eb00020db97953ebe64536d7))
* **server:** file transfers and readable errors for the Python connector 4.x ([#490](https://github.com/yusukensanta/snowmock/issues/490)) ([c1cef98](https://github.com/yusukensanta/snowmock/commit/c1cef98a226c34cd49c24f73e0259b6ff83421a4))
* **server:** file transfers with the Go driver ([#505](https://github.com/yusukensanta/snowmock/issues/505)) ([2b162dd](https://github.com/yusukensanta/snowmock/commit/2b162dd63567b02f138661d8627a1baf86bfa37d))
* **server:** the JDBC driver logs in and transfers files ([#501](https://github.com/yusukensanta/snowmock/issues/501)) ([2dc3da0](https://github.com/yusukensanta/snowmock/commit/2dc3da066a4cff4186c9317140e07da811b1e3b5))
* **service:** ALTER TABLE ... ALTER COLUMN for NOT NULL, types and defaults ([5099562](https://github.com/yusukensanta/snowmock/commit/5099562075ba4395cab3589efc45889c4f33bb40))
* **service:** APPLICABLE_ROLES and ENABLED_ROLES in INFORMATION_SCHEMA ([#529](https://github.com/yusukensanta/snowmock/issues/529)) ([9eba5c7](https://github.com/yusukensanta/snowmock/commit/9eba5c7f1c8bc226bc1a1eb3a639a8ad6d31f566))
* **service:** bind variables of the timestamp types ([fde7a1b](https://github.com/yusukensanta/snowmock/commit/fde7a1b85b05528b40326402001a239df313979c))
* **service:** blocks of Snowflake Scripting ([aff0cab](https://github.com/yusukensanta/snowmock/commit/aff0cab77c99b91ba956ecc9c64b5d753b97b298))
* **service:** CALL of procedures written in SQL ([dccc8ac](https://github.com/yusukensanta/snowmock/commit/dccc8ac1e97870f0a9ff0372cf2dfa4f95dda747))
* **service:** calls of scalar functions written in SQL ([e525a25](https://github.com/yusukensanta/snowmock/commit/e525a25c7a29169e852373ab57124f4683d10bc5))
* **service:** calls of table functions written in SQL ([2015390](https://github.com/yusukensanta/snowmock/commit/2015390aa61af023949e78275b8279be91980bdd))
* **service:** COMMENT ON DATABASE and SCHEMA ([e525a25](https://github.com/yusukensanta/snowmock/commit/e525a25c7a29169e852373ab57124f4683d10bc5))
* **service:** COMMENT ON, and comments in ALTER TABLE ([#547](https://github.com/yusukensanta/snowmock/issues/547)) ([31c8ebc](https://github.com/yusukensanta/snowmock/commit/31c8ebccf8227ab1245fe0bd3e07c419f7055925))
* **service:** context functions of the session, roles and transactions ([e525a25](https://github.com/yusukensanta/snowmock/commit/e525a25c7a29169e852373ab57124f4683d10bc5))
* **service:** context functions wherever an expression can be ([e525a25](https://github.com/yusukensanta/snowmock/commit/e525a25c7a29169e852373ab57124f4683d10bc5))
* **service:** COPY INTO &lt;location&gt; unloads to internal stages ([#453](https://github.com/yusukensanta/snowmock/issues/453)) ([8ccaa90](https://github.com/yusukensanta/snowmock/commit/8ccaa90d838e9379af8941980e51f90c9d9b8084))
* **service:** COPY INTO &lt;table&gt; goes on after errors in CSV files, and matches a header ([#476](https://github.com/yusukensanta/snowmock/issues/476)) ([85baf25](https://github.com/yusukensanta/snowmock/commit/85baf25efc54deadbe97635e6abac66b10b8736f))
* **service:** COPY INTO &lt;table&gt; loads JSON files and computes expressions ([#445](https://github.com/yusukensanta/snowmock/issues/445)) ([b385fdd](https://github.com/yusukensanta/snowmock/commit/b385fddf9bd97cd4125fcc30adb2afc4dd9c6893))
* **service:** COPY INTO a table with a TIMESTAMP_TZ column ([fde7a1b](https://github.com/yusukensanta/snowmock/commit/fde7a1b85b05528b40326402001a239df313979c))
* **service:** CREATE SCHEMA and DATABASE … CLONE ([3e98c85](https://github.com/yusukensanta/snowmock/commit/3e98c85b271f9b9a12be2a352702493253f20e31))
* **service:** CREATE TABLE … CLONE ([a2fde7b](https://github.com/yusukensanta/snowmock/commit/a2fde7bd0c1e7fbeef56542a7104a41e261651f8))
* **service:** CREATE TABLE (a INT, …) AS SELECT ([#571](https://github.com/yusukensanta/snowmock/issues/571)) ([8e5f054](https://github.com/yusukensanta/snowmock/commit/8e5f0549813dbe063d0b7e3a6d1082071b4130ac))
* **service:** date and time formats of a file format, TRUNCATECOLUMNS and ENFORCE_LENGTH in COPY ([1d88330](https://github.com/yusukensanta/snowmock/commit/1d883302ecfe56a3fe9bb40fb67bea7944254595))
* **service:** DELETE, UPDATE and TRUNCATE TABLE over one table ([#403](https://github.com/yusukensanta/snowmock/issues/403)) ([c93bf78](https://github.com/yusukensanta/snowmock/commit/c93bf783ab87fb953a49a0360117e5f5a674c5ba))
* **service:** DESCRIBE DATABASE and DESCRIBE SCHEMA; the Snowflake CLI is tested in CI ([0e2e24a](https://github.com/yusukensanta/snowmock/commit/0e2e24a8a45076bc6c8190cc3cc5b839ea55b487))
* **service:** DESCRIBE TABLE and DESCRIBE VIEW show a view's columns ([#570](https://github.com/yusukensanta/snowmock/issues/570)) ([74765aa](https://github.com/yusukensanta/snowmock/commit/74765aaf5015e1df5d9145595d0aa8c045c6922f))
* **service:** exceptions in blocks ([e54b779](https://github.com/yusukensanta/snowmock/commit/e54b779fd3419a7fe002c34b4b75867cc1945912))
* **service:** EXECUTE IMMEDIATE FROM a staged file ([656c3c2](https://github.com/yusukensanta/snowmock/commit/656c3c25e12a293545b5a1943c17fbe3f7942373))
* **service:** EXECUTE IMMEDIATE of one statement ([9f3b84d](https://github.com/yusukensanta/snowmock/commit/9f3b84d7cf48cba1e5b0a77b7bfbab013ded6f16))
* **service:** EXPLAIN ([2015390](https://github.com/yusukensanta/snowmock/commit/2015390aa61af023949e78275b8279be91980bdd))
* **service:** field delimiters of several characters in COPY INTO &lt;table&gt; ([28a4daf](https://github.com/yusukensanta/snowmock/commit/28a4dafb3536db4ea658247f3358047c212fecd8))
* **service:** functions whose body is a block ([1d88330](https://github.com/yusukensanta/snowmock/commit/1d883302ecfe56a3fe9bb40fb67bea7944254595))
* **service:** GET and REMOVE for files in internal stages ([#411](https://github.com/yusukensanta/snowmock/issues/411)) ([ee2ea90](https://github.com/yusukensanta/snowmock/commit/ee2ea90ed1678b4ca8156c796194ac9222837b8b))
* **service:** GET_DDL of tables, views, schemas, databases, sequences and file formats ([2015390](https://github.com/yusukensanta/snowmock/commit/2015390aa61af023949e78275b8279be91980bdd))
* **service:** GRANT OWNERSHIP ([#448](https://github.com/yusukensanta/snowmock/issues/448)) ([044db25](https://github.com/yusukensanta/snowmock/commit/044db258e2df1d376bbdeec791f7629b5e14bfc5))
* **service:** GRANT, REVOKE and SHOW GRANTS as recorded from Snowflake ([#442](https://github.com/yusukensanta/snowmock/issues/442)) ([7dc4ffd](https://github.com/yusukensanta/snowmock/commit/7dc4ffd83430b667e440db97d95522958baf8b81))
* **service:** INFER_SCHEMA for Parquet files, so write_pandas can create the table ([#413](https://github.com/yusukensanta/snowmock/issues/413)) ([352744d](https://github.com/yusukensanta/snowmock/commit/352744da07ca34afe00cea41cb898cd7a95297dd))
* **service:** INSERT ALL and INSERT FIRST ([e525a25](https://github.com/yusukensanta/snowmock/commit/e525a25c7a29169e852373ab57124f4683d10bc5))
* **service:** INSERT OVERWRITE INTO, and no window function in an UPDATE or DELETE ([#429](https://github.com/yusukensanta/snowmock/issues/429)) ([f498fdd](https://github.com/yusukensanta/snowmock/commit/f498fdd01da6823fe84af9cfa3575a19f407a266))
* **service:** keep and copy grants with COPY GRANTS ([#588](https://github.com/yusukensanta/snowmock/issues/588)) ([404c068](https://github.com/yusukensanta/snowmock/commit/404c0687ff1342d45b247ce14bfcee3fa2f40c56))
* **service:** keep and show CLUSTER BY and the retention of a table ([#595](https://github.com/yusukensanta/snowmock/issues/595)) ([7302c3b](https://github.com/yusukensanta/snowmock/commit/7302c3b5125a6440269c00bb0aaa538d3c9df411))
* **service:** list the columns of views ([#598](https://github.com/yusukensanta/snowmock/issues/598)) ([8bcf7ad](https://github.com/yusukensanta/snowmock/commit/8bcf7adb5167f5c3b464880d7fae876fe7a848a2))
* **service:** loops in blocks ([e54b779](https://github.com/yusukensanta/snowmock/commit/e54b779fd3419a7fe002c34b4b75867cc1945912))
* **service:** MERGE with UPDATE, DELETE and INSERT clauses ([#418](https://github.com/yusukensanta/snowmock/issues/418)) ([b2716eb](https://github.com/yusukensanta/snowmock/commit/b2716ebd247a7576cba8b3afa3b8b815ed2bf4e9))
* **service:** MERGE, UPDATE, DELETE and INSERT OVERWRITE answer as recorded from Snowflake ([#447](https://github.com/yusukensanta/snowmock/issues/447)) ([f82c265](https://github.com/yusukensanta/snowmock/commit/f82c2654832fb1f9ff40ec42d83004df547846b3))
* **service:** ON_ERROR for JSON and Parquet files and computed values ([#491](https://github.com/yusukensanta/snowmock/issues/491)) ([a5c6bb8](https://github.com/yusukensanta/snowmock/commit/a5c6bb8d1bc1f4a9663ff7f8e517fa270d1577a8))
* **service:** Parquet records as VARIANT values ([#467](https://github.com/yusukensanta/snowmock/issues/467)) ([521be56](https://github.com/yusukensanta/snowmock/commit/521be5688b477f444a5e58ba2f55c6a2aa3c4355))
* **service:** PUT, LIST and COPY INTO a table for CSV in internal stages ([#409](https://github.com/yusukensanta/snowmock/issues/409)) ([6aa5ea7](https://github.com/yusukensanta/snowmock/commit/6aa5ea71d2747af31cae4176b7b2c13ca9d711ce))
* **service:** read large array binds from a stage ([#531](https://github.com/yusukensanta/snowmock/issues/531)) ([33875ad](https://github.com/yusukensanta/snowmock/commit/33875ad52e3f0ac30d8b2c8d6693b74ee8569b9b)), closes [#91](https://github.com/yusukensanta/snowmock/issues/91)
* **service:** read views in queries, CREATE TABLE AS SELECT and LIKE ([#404](https://github.com/yusukensanta/snowmock/issues/404)) ([8e7da46](https://github.com/yusukensanta/snowmock/commit/8e7da46833245fe611f2c84a45b79ef397e71736))
* **service:** result sets and cursors in blocks ([e54b779](https://github.com/yusukensanta/snowmock/commit/e54b779fd3419a7fe002c34b4b75867cc1945912))
* **service:** SELECT from staged CSV and JSON files ([#457](https://github.com/yusukensanta/snowmock/issues/457)) ([efd4a78](https://github.com/yusukensanta/snowmock/commit/efd4a78622fced68fd4dfd97e573a2b688941ac5))
* **service:** SHOW OBJECTS, COLUMNS and KEYS, and constraints as recorded on Snowflake ([#471](https://github.com/yusukensanta/snowmock/issues/471)) ([dac6773](https://github.com/yusukensanta/snowmock/commit/dac677302cc0930ec931d66ddff5ce7696e41b14))
* **service:** TEMPORARY stages and file formats belong to their session ([#499](https://github.com/yusukensanta/snowmock/issues/499)) ([759a7e3](https://github.com/yusukensanta/snowmock/commit/759a7e304a4dd6a37c178aacb6a79f9d3121644a))
* **service:** TEMPORARY tables belong to their session ([#508](https://github.com/yusukensanta/snowmock/issues/508)) ([ee11127](https://github.com/yusukensanta/snowmock/commit/ee111278af05d73192b0957ede480f4fa3e098c8))
* **service:** transactions: BEGIN, COMMIT, ROLLBACK and autocommit off ([#419](https://github.com/yusukensanta/snowmock/issues/419)) ([66600b2](https://github.com/yusukensanta/snowmock/commit/66600b2fd13ca594469b3e684065e6dc02c56694))
* **service:** UNDROP SCHEMA and UNDROP DATABASE ([c790121](https://github.com/yusukensanta/snowmock/commit/c790121d25628ab82d11297fd8b3f61382e6918b))
* **service:** UNDROP TABLE ([86437a0](https://github.com/yusukensanta/snowmock/commit/86437a087ba13741e1af4c70e2278b6dcd1c9d8e))
* **service:** UPDATE ... FROM and DELETE ... USING with one source ([#427](https://github.com/yusukensanta/snowmock/issues/427)) ([3a1525f](https://github.com/yusukensanta/snowmock/commit/3a1525fc3446d780829789693996d742b79c00ad))
* **service:** USE SECONDARY ROLES and CURRENT_SECONDARY_ROLES() ([#454](https://github.com/yusukensanta/snowmock/issues/454)) ([e4c210f](https://github.com/yusukensanta/snowmock/commit/e4c210f9b5966639fe36d2671c087012b2dcd70c))
* **service:** VALIDATION_MODE for JSON and Parquet files ([2e522f7](https://github.com/yusukensanta/snowmock/commit/2e522f7b51b3d5c4facb0b6f127dae184063343c))
* **service:** VIEW_DEFINITION and SHOW VIEWS text as Snowflake writes them ([e525a25](https://github.com/yusukensanta/snowmock/commit/e525a25c7a29169e852373ab57124f4683d10bc5))
* **service:** write_pandas: Parquet files, COPY transformations and IDENTIFIER(?) ([#412](https://github.com/yusukensanta/snowmock/issues/412)) ([e783c77](https://github.com/yusukensanta/snowmock/commit/e783c7708604b1968513acce1d0d1038ff66f89f))
* **sql:** $1 names a column by its place in any source ([2015390](https://github.com/yusukensanta/snowmock/commit/2015390aa61af023949e78275b8279be91980bdd))
* **sql:** aliases of the SELECT list in WHERE, ON and later items ([#556](https://github.com/yusukensanta/snowmock/issues/556)) ([08f5444](https://github.com/yusukensanta/snowmock/commit/08f54447c9a712567d52ebfdc5adaf140d88a85a))
* **sql:** ALTER TABLE ... RENAME COLUMN ([9fea358](https://github.com/yusukensanta/snowmock/commit/9fea358b801cab96feb5f818309217e4ac74dc8c))
* **sql:** columns by place over a * of a location beside a FLATTEN ([5d27a53](https://github.com/yusukensanta/snowmock/commit/5d27a53146825d36554ba6574f4a08c50b5d8d20))
* **sql:** CONNECT BY over one table with PRIOR equalities and LEVEL ([dccc8ac](https://github.com/yusukensanta/snowmock/commit/dccc8ac1e97870f0a9ff0372cf2dfa4f95dda747))
* **sql:** CONNECT_BY_ROOT, SYS_CONNECT_BY_PATH and other conditions in CONNECT BY ([4850a30](https://github.com/yusukensanta/snowmock/commit/4850a301e55c76978c5468fdb6181e7d14a91ad0))
* **sql:** db..name names an object of PUBLIC ([e525a25](https://github.com/yusukensanta/snowmock/commit/e525a25c7a29169e852373ab57124f4683d10bc5))
* **sql:** DESCRIBE TABLE ... TYPE = COLUMNS; SQLAlchemy is tested in CI ([2a920d5](https://github.com/yusukensanta/snowmock/commit/2a920d5d63466be7eb00020db97953ebe64536d7))
* **sql:** FETCH ([9f3b84d](https://github.com/yusukensanta/snowmock/commit/9f3b84d7cf48cba1e5b0a77b7bfbab013ded6f16))
* **sql:** GREATEST_IGNORE_NULLS and LEAST_IGNORE_NULLS ([9f3b84d](https://github.com/yusukensanta/snowmock/commit/9f3b84d7cf48cba1e5b0a77b7bfbab013ded6f16))
* **sql:** LIKE and ILIKE with another escape character ([2e522f7](https://github.com/yusukensanta/snowmock/commit/2e522f7b51b3d5c4facb0b6f127dae184063343c))
* **sql:** LIKE ANY, ILIKE ANY and LIKE ALL ([cd0572d](https://github.com/yusukensanta/snowmock/commit/cd0572dbe3b06f5380af39a9b6c86b594950d539))
* **sql:** MERGE, UPDATE and DELETE straight from a staged location ([#524](https://github.com/yusukensanta/snowmock/issues/524)) ([46b2fad](https://github.com/yusukensanta/snowmock/commit/46b2fadc2752f0cc3247427c67ea59f2a28b5e33))
* **sql:** MINUS ([2015390](https://github.com/yusukensanta/snowmock/commit/2015390aa61af023949e78275b8279be91980bdd))
* **sql:** OBJECT_CONSTRUCT(*) over USING joins and with EXCLUDE ([e525a25](https://github.com/yusukensanta/snowmock/commit/e525a25c7a29169e852373ab57124f4683d10bc5))
* **sql:** ORDER BY ALL ([9f3b84d](https://github.com/yusukensanta/snowmock/commit/9f3b84d7cf48cba1e5b0a77b7bfbab013ded6f16))
* **sql:** PERCENTILE_CONT over a partition ([2c94a0a](https://github.com/yusukensanta/snowmock/commit/2c94a0a44894d88be60e5f0865f25ac242b7ba0c))
* **sql:** PIVOT over a list of values ([c790121](https://github.com/yusukensanta/snowmock/commit/c790121d25628ab82d11297fd8b3f61382e6918b))
* **sql:** PIVOT over ANY and over a subquery ([2015390](https://github.com/yusukensanta/snowmock/commit/2015390aa61af023949e78275b8279be91980bdd))
* **sql:** PIVOT with LISTAGG and COUNT_IF ([e54b779](https://github.com/yusukensanta/snowmock/commit/e54b779fd3419a7fe002c34b4b75867cc1945912))
* **sql:** RELY, COMMENT and the other options of a key ([#553](https://github.com/yusukensanta/snowmock/issues/553)) ([1a3869e](https://github.com/yusukensanta/snowmock/commit/1a3869e9cd4d98b973e6b71158b4a212dbe277d5))
* **sql:** SAMPLE and TABLESAMPLE ([9f3b84d](https://github.com/yusukensanta/snowmock/commit/9f3b84d7cf48cba1e5b0a77b7bfbab013ded6f16))
* **sql:** SELECT TOP n ([2015390](https://github.com/yusukensanta/snowmock/commit/2015390aa61af023949e78275b8279be91980bdd))
* **sql:** TABLE(GETNEXTVAL(sequence)) ([a52eeb5](https://github.com/yusukensanta/snowmock/commit/a52eeb5c92bd15a43cd8bbcb320b96663df3462d))
* **sql:** TABLE(GETNEXTVAL) behind a comma, in brackets and in UPDATE and DELETE ([28a4daf](https://github.com/yusukensanta/snowmock/commit/28a4dafb3536db4ea658247f3358047c212fecd8))
* **sql:** take any expression in a tuple of an IN ([3f518ec](https://github.com/yusukensanta/snowmock/commit/3f518ecb443cef23c56e967f7c595d4f2affe94f))
* **sql:** take INFER_SCHEMA with the ORDER BY that Snowpark writes ([c21916b](https://github.com/yusukensanta/snowmock/commit/c21916b33f0d77db6ebaa9b97f6b572487b677c2))
* **sql:** take what Snowpark sends to open and close a session's work; Snowpark is tested in CI ([2a920d5](https://github.com/yusukensanta/snowmock/commit/2a920d5d63466be7eb00020db97953ebe64536d7))
* **sql:** UNPIVOT with INCLUDE and EXCLUDE NULLS ([e525a25](https://github.com/yusukensanta/snowmock/commit/e525a25c7a29169e852373ab57124f4683d10bc5))


### Bug Fixes

* **catalog:** keys over the same columns, as Snowflake has them ([416c008](https://github.com/yusukensanta/snowmock/commit/416c008938ad13857ece37afb6732b1d80aac4df))
* **catalog:** refuse a TIMESTAMP_TYPE_MAPPING that a session would not follow ([4850a30](https://github.com/yusukensanta/snowmock/commit/4850a301e55c76978c5468fdb6181e7d14a91ad0))
* **catalog:** UNDROP brings the grants of the object back ([#535](https://github.com/yusukensanta/snowmock/issues/535)) ([d4d0d4c](https://github.com/yusukensanta/snowmock/commit/d4d0d4c0d246af151e5671b5434ee76bcb46d131))
* **docker:** a new named volume on /data is writable ([42521bd](https://github.com/yusukensanta/snowmock/commit/42521bda99a682fa6989a4c00b38af98d2a63021))
* **exec:** a BINARY column reads text as hexadecimal ([#468](https://github.com/yusukensanta/snowmock/issues/468)) ([79dc69b](https://github.com/yusukensanta/snowmock/commit/79dc69b3516d8bf4fec3d4e25a5f70fad22df196))
* **exec:** a BOOLEAN compares with a string, as on Snowflake ([b1b8bac](https://github.com/yusukensanta/snowmock/commit/b1b8bac8add33eef097f68a78cd711a3e8a0cac1))
* **exec:** a BOOLEAN is cast to a NUMBER, and not to a FLOAT ([b1b8bac](https://github.com/yusukensanta/snowmock/commit/b1b8bac8add33eef097f68a78cd711a3e8a0cac1))
* **exec:** a filter on a BINARY column finds its rows ([#462](https://github.com/yusukensanta/snowmock/issues/462)) ([a3c49b1](https://github.com/yusukensanta/snowmock/commit/a3c49b106173d1524d16cf0ba41a933ad4c8ac03)), closes [#460](https://github.com/yusukensanta/snowmock/issues/460)
* **exec:** a FLOAT divided by zero fails, as on Snowflake ([#572](https://github.com/yusukensanta/snowmock/issues/572)) ([771fc6c](https://github.com/yusukensanta/snowmock/commit/771fc6c48ad33feafc97e5637c4e65a55cf44bc9))
* **exec:** a group of TIMESTAMP_TZ values shows the smallest offset ([fde7a1b](https://github.com/yusukensanta/snowmock/commit/fde7a1b85b05528b40326402001a239df313979c))
* **exec:** a LATERAL over a named subquery, and Snowflake's subquery errors ([4ab8a2d](https://github.com/yusukensanta/snowmock/commit/4ab8a2d33aa5a0e975f1e5fffe2d494542a7546b))
* **exec:** a LIMIT above a window function takes no rows from it ([#539](https://github.com/yusukensanta/snowmock/issues/539)) ([3d3ff80](https://github.com/yusukensanta/snowmock/commit/3d3ff8014566ac0d8a2d6327958b01a1d83fbb4f))
* **exec:** a part of a word is no boolean ([416c008](https://github.com/yusukensanta/snowmock/commit/416c008938ad13857ece37afb6732b1d80aac4df))
* **exec:** a recursive step that names a computed column like the CTE's ([e525a25](https://github.com/yusukensanta/snowmock/commit/e525a25c7a29169e852373ab57124f4683d10bc5))
* **exec:** a string in a tuple IN and a LAG default is read as the type beside it ([4ab8a2d](https://github.com/yusukensanta/snowmock/commit/4ab8a2d33aa5a0e975f1e5fffe2d494542a7546b))
* **exec:** a time in a VARIANT keeps the scale of its type ([4850a30](https://github.com/yusukensanta/snowmock/commit/4850a301e55c76978c5468fdb6181e7d14a91ad0))
* **exec:** a VARIANT too large for a NUMBER fails as on Snowflake ([28a4daf](https://github.com/yusukensanta/snowmock/commit/28a4dafb3536db4ea658247f3358047c212fecd8))
* **exec:** aggregates of a column and its cast in one SELECT, and MEDIAN of an integer is a NUMBER ([86437a0](https://github.com/yusukensanta/snowmock/commit/86437a087ba13741e1af4c70e2278b6dcd1c9d8e))
* **exec:** ARRAY_CONSTRUCT_COMPACT keeps JSON null ([5d27a53](https://github.com/yusukensanta/snowmock/commit/5d27a53146825d36554ba6574f4a08c50b5d8d20))
* **exec:** compare a DATE outside 1677 to 2262 with a timestamp ([#536](https://github.com/yusukensanta/snowmock/issues/536)) ([fd66ace](https://github.com/yusukensanta/snowmock/commit/fd66aced4a73a506470ca4667ba432c76e23de8d))
* **exec:** compare a TIMESTAMP_TZ by its instant and cast to it in the session zone ([#593](https://github.com/yusukensanta/snowmock/issues/593)) ([6afe849](https://github.com/yusukensanta/snowmock/commit/6afe84903094356ca5dd4541b0db8d77d212742a))
* **exec:** compare a tuple IN list part by part ([656c3c2](https://github.com/yusukensanta/snowmock/commit/656c3c25e12a293545b5a1943c17fbe3f7942373))
* **exec:** CONNECT BY ends a cycle through bytes and NULLs ([1d88330](https://github.com/yusukensanta/snowmock/commit/1d883302ecfe56a3fe9bb40fb67bea7944254595))
* **exec:** convert a string beside a number in a set operation ([e525a25](https://github.com/yusukensanta/snowmock/commit/e525a25c7a29169e852373ab57124f4683d10bc5))
* **exec:** convert strings beside other types in conditionals ([3f518ec](https://github.com/yusukensanta/snowmock/commit/3f518ecb443cef23c56e967f7c595d4f2affe94f))
* **exec:** correlated scalar subqueries as Snowflake has them ([#496](https://github.com/yusukensanta/snowmock/issues/496)) ([4059900](https://github.com/yusukensanta/snowmock/commit/40599007705d24a8d5baf1a0ed95f84b61b709b9)), closes [#345](https://github.com/yusukensanta/snowmock/issues/345) [#346](https://github.com/yusukensanta/snowmock/issues/346)
* **exec:** COUNT is NUMBER(18,0) from planning on; LEN; longer path values ([656c3c2](https://github.com/yusukensanta/snowmock/commit/656c3c25e12a293545b5a1943c17fbe3f7942373))
* **exec:** COUNT of a VARIANT leaves JSON null out ([5d27a53](https://github.com/yusukensanta/snowmock/commit/5d27a53146825d36554ba6574f4a08c50b5d8d20))
* **exec:** date arithmetic without INTERVAL has Snowflake's types and errors ([a52eeb5](https://github.com/yusukensanta/snowmock/commit/a52eeb5c92bd15a43cd8bbcb320b96663df3462d))
* **exec:** DATE_PART and DATE_TRUNC refuse what Snowflake refuses and read TIMESTAMP_TZ ([dccc8ac](https://github.com/yusukensanta/snowmock/commit/dccc8ac1e97870f0a9ff0372cf2dfa4f95dda747))
* **exec:** functions give Snowflake's values and errors ([#393](https://github.com/yusukensanta/snowmock/issues/393)) ([699ee1d](https://github.com/yusukensanta/snowmock/commit/699ee1d57298d033dd7f1c2f37e6ef5637f9fb65))
* **exec:** give a VALUES column one type from all its cells ([c21916b](https://github.com/yusukensanta/snowmock/commit/c21916b33f0d77db6ebaa9b97f6b572487b677c2))
* **exec:** INITCAP and REPLACE read numbers, dates and times as text ([4850a30](https://github.com/yusukensanta/snowmock/commit/4850a301e55c76978c5468fdb6181e7d14a91ad0))
* **exec:** IS NULL keeps the errors of what it looks at ([3e98c85](https://github.com/yusukensanta/snowmock/commit/3e98c85b271f9b9a12be2a352702493253f20e31))
* **exec:** keep the fractions of a second of a conditional over a UNION column ([2a920d5](https://github.com/yusukensanta/snowmock/commit/2a920d5d63466be7eb00020db97953ebe64536d7))
* **exec:** keep the scale of GREATEST, LEAST and NULLIF over times ([5099562](https://github.com/yusukensanta/snowmock/commit/5099562075ba4395cab3589efc45889c4f33bb40))
* **exec:** keys of a joined subquery and RANDOM() in HAVING no longer lose rows ([#474](https://github.com/yusukensanta/snowmock/issues/474)) ([8db95ce](https://github.com/yusukensanta/snowmock/commit/8db95ce3c59d87be576fd957a33fef2e4d881958)), closes [#388](https://github.com/yusukensanta/snowmock/issues/388) [#336](https://github.com/yusukensanta/snowmock/issues/336)
* **exec:** LEFT, RIGHT, REVERSE, LPAD, RPAD and SUBSTR of bytes are bytes ([#482](https://github.com/yusukensanta/snowmock/issues/482)) ([36f11fe](https://github.com/yusukensanta/snowmock/commit/36f11fec8d1298e337eca31b9e9a61d5d8167f3e))
* **exec:** lengths of STRTOK, string aggregates and grouping set keys ([4850a30](https://github.com/yusukensanta/snowmock/commit/4850a301e55c76978c5468fdb6181e7d14a91ad0))
* **exec:** LIKE reads a BOOLEAN as text ([2a920d5](https://github.com/yusukensanta/snowmock/commit/2a920d5d63466be7eb00020db97953ebe64536d7))
* **exec:** long constants in string functions no longer panic ([#493](https://github.com/yusukensanta/snowmock/issues/493)) ([835f859](https://github.com/yusukensanta/snowmock/commit/835f859110a50d221b5b771ee0e97ff7780a31ec))
* **exec:** MEDIAN and PERCENTILE_CONT of a VARIANT, STDDEV of strings ([a52eeb5](https://github.com/yusukensanta/snowmock/commit/a52eeb5c92bd15a43cd8bbcb320b96663df3462d))
* **exec:** nested Parquet columns as JSON, fractions of a second, strings as objects ([fde7a1b](https://github.com/yusukensanta/snowmock/commit/fde7a1b85b05528b40326402001a239df313979c))
* **exec:** numbers cast to timestamps count seconds, and columns cut to their scale ([#479](https://github.com/yusukensanta/snowmock/issues/479)) ([b3e6114](https://github.com/yusukensanta/snowmock/commit/b3e611463f0effeffff7170c812b3b77318d8480))
* **exec:** one NaN, whatever float arithmetic computed it ([4850a30](https://github.com/yusukensanta/snowmock/commit/4850a301e55c76978c5468fdb6181e7d14a91ad0))
* **exec:** ORDER BY ALL over a star, VALUES and UNION BY NAME ([dccc8ac](https://github.com/yusukensanta/snowmock/commit/dccc8ac1e97870f0a9ff0372cf2dfa4f95dda747))
* **exec:** read CSV fields and report their errors as Snowflake does ([e54b779](https://github.com/yusukensanta/snowmock/commit/e54b779fd3419a7fe002c34b4b75867cc1945912))
* **exec:** record string lengths inside subquery expressions ([2015390](https://github.com/yusukensanta/snowmock/commit/2015390aa61af023949e78275b8279be91980bdd))
* **exec:** refuse a FLOAT that the NUMBER column of a UNION or VALUES list can't hold ([c21916b](https://github.com/yusukensanta/snowmock/commit/c21916b33f0d77db6ebaa9b97f6b572487b677c2))
* **exec:** refuse a LATERAL whose DISTINCT would repeat rows ([fde7a1b](https://github.com/yusukensanta/snowmock/commit/fde7a1b85b05528b40326402001a239df313979c))
* **exec:** refuse comparisons of types that Snowflake doesn't compare ([aff0cab](https://github.com/yusukensanta/snowmock/commit/aff0cab77c99b91ba956ecc9c64b5d753b97b298))
* **exec:** refuse expressions that mix BINARY and strings ([#477](https://github.com/yusukensanta/snowmock/issues/477)) ([bcde057](https://github.com/yusukensanta/snowmock/commit/bcde057e662daf69378ca1215eb45bca9f2da9d3))
* **exec:** refuse GENERATOR with a TIMELIMIT and no ROWCOUNT ([9fea358](https://github.com/yusukensanta/snowmock/commit/9fea358b801cab96feb5f818309217e4ac74dc8c))
* **exec:** REPLACE, INITCAP, SPLIT_PART and FACTORIAL answer as Snowflake ([5d27a53](https://github.com/yusukensanta/snowmock/commit/5d27a53146825d36554ba6574f4a08c50b5d8d20))
* **exec:** round a double in a VARIANT from its binary value ([9fea358](https://github.com/yusukensanta/snowmock/commit/9fea358b801cab96feb5f818309217e4ac74dc8c))
* **exec:** run EXISTS and correlated subqueries in an inner join's ON ([e525a25](https://github.com/yusukensanta/snowmock/commit/e525a25c7a29169e852373ab57124f4683d10bc5))
* **exec:** SIGN evaluates its argument once and is 0 for -0.0 and NaN ([1d88330](https://github.com/yusukensanta/snowmock/commit/1d883302ecfe56a3fe9bb40fb67bea7944254595))
* **exec:** Snowflake's errors for a column that isn't grouped ([#550](https://github.com/yusukensanta/snowmock/issues/550)) ([729cda1](https://github.com/yusukensanta/snowmock/commit/729cda1a3a619f9ce0f83e556e63199de0cfe3cd))
* **exec:** Snowflake's PERCENTILE_CONT and variance, and strings in aggregates ([2e522f7](https://github.com/yusukensanta/snowmock/commit/2e522f7b51b3d5c4facb0b6f127dae184063343c))
* **exec:** STRIP_NULL_VALUES makes a null of an array undefined ([4850a30](https://github.com/yusukensanta/snowmock/commit/4850a301e55c76978c5468fdb6181e7d14a91ad0))
* **exec:** sum and average a bare NULL as a NUMBER(18,0) ([3f518ec](https://github.com/yusukensanta/snowmock/commit/3f518ecb443cef23c56e967f7c595d4f2affe94f))
* **exec:** SUM and AVG fail where they pass 38 digits, as on Snowflake ([#510](https://github.com/yusukensanta/snowmock/issues/510)) ([46a9baa](https://github.com/yusukensanta/snowmock/commit/46a9baa712a6ed713238cea6164feed478a79af9))
* **exec:** take a FLOAT place of ROUND and TRUNC as a real exponent ([e525a25](https://github.com/yusukensanta/snowmock/commit/e525a25c7a29169e852373ab57124f4683d10bc5))
* **exec:** the HAVING of a LATERAL takes outer rows away ([#534](https://github.com/yusukensanta/snowmock/issues/534)) ([d929aa6](https://github.com/yusukensanta/snowmock/commit/d929aa6f8479cc7f54b6e1742293dda61719d661))
* **exec:** the text of FLOAT, TIMESTAMP_NTZ and TIME is Snowflake's ([#444](https://github.com/yusukensanta/snowmock/issues/444)) ([074ae01](https://github.com/yusukensanta/snowmock/commit/074ae01ddfa39226417049e3257c85344e87e12e))
* **exec:** TIMESTAMP_TZ offsets of one instant in tuple IN and DISTINCT aggregates ([4ab8a2d](https://github.com/yusukensanta/snowmock/commit/4ab8a2d33aa5a0e975f1e5fffe2d494542a7546b))
* **exec:** type AVG(DISTINCT) as Snowflake does and cut it ([9f3b84d](https://github.com/yusukensanta/snowmock/commit/9f3b84d7cf48cba1e5b0a77b7bfbab013ded6f16))
* **exec:** typed cells beside NULL and literals in a VALUES list ([#485](https://github.com/yusukensanta/snowmock/issues/485)) ([e7cc96d](https://github.com/yusukensanta/snowmock/commit/e7cc96d75a801d61b4eb100d9d8d34a56c6fc9b1))
* **exec:** widen a recursive CTE's number column to its step's scale ([9fea358](https://github.com/yusukensanta/snowmock/commit/9fea358b801cab96feb5f818309217e4ac74dc8c))
* **exec:** widen the column of LAG and LEAD for a number default ([5099562](https://github.com/yusukensanta/snowmock/commit/5099562075ba4395cab3589efc45889c4f33bb40))
* **exec:** write a date outside the years 0 to 9999 as Snowflake does ([dccc8ac](https://github.com/yusukensanta/snowmock/commit/dccc8ac1e97870f0a9ff0372cf2dfa4f95dda747))
* **exec:** write NULL in an enclosed unload as Snowflake does ([e54b779](https://github.com/yusukensanta/snowmock/commit/e54b779fd3419a7fe002c34b4b75867cc1945912))
* lengths of texts of a VARIANT, and no number as its DEFAULT ([28a4daf](https://github.com/yusukensanta/snowmock/commit/28a4dafb3536db4ea658247f3358047c212fecd8))
* **protocol:** fractions of a second before 1970 reach drivers right ([#472](https://github.com/yusukensanta/snowmock/issues/472)) ([4198a29](https://github.com/yusukensanta/snowmock/commit/4198a292d033c68ca5b97270f34a5fe2e1b5a7ff))
* **server:** GET with the Node.js driver ([#506](https://github.com/yusukensanta/snowmock/issues/506)) ([bd25fa9](https://github.com/yusukensanta/snowmock/commit/bd25fa97225f0207143cb4eaa4dd15e137ac9c22))
* **server:** remove --strict, which did nothing ([3f518ec](https://github.com/yusukensanta/snowmock/commit/3f518ecb443cef23c56e967f7c595d4f2affe94f))
* **server:** the parameters of a query request count for its statement ([b1b8bac](https://github.com/yusukensanta/snowmock/commit/b1b8bac8add33eef097f68a78cd711a3e8a0cac1))
* **service:** a COPY beside a COPY PURGE gives no internal error ([e525a25](https://github.com/yusukensanta/snowmock/commit/e525a25c7a29169e852373ab57124f4683d10bc5))
* **service:** a FLOAT of an unloaded Parquet file has 32 bits, and its timestamps are cut towards 1970 ([b1b8bac](https://github.com/yusukensanta/snowmock/commit/b1b8bac8add33eef097f68a78cd711a3e8a0cac1))
* **service:** a listed file that is gone is an error at once ([2c94a0a](https://github.com/yusukensanta/snowmock/commit/2c94a0a44894d88be60e5f0865f25ac242b7ba0c))
* **service:** a stage takes its file format by its name alone ([42521bd](https://github.com/yusukensanta/snowmock/commit/42521bda99a682fa6989a4c00b38af98d2a63021))
* **service:** a statement writes only to the table it has read ([#552](https://github.com/yusukensanta/snowmock/issues/552)) ([ffe426c](https://github.com/yusukensanta/snowmock/commit/ffe426cf43ee3c8bf18001f02e627e88eafd643f))
* **service:** binds, variables and named formats in staged statements ([#500](https://github.com/yusukensanta/snowmock/issues/500)) ([6cb5475](https://github.com/yusukensanta/snowmock/commit/6cb5475bf0619db1c0a3eb482986f28fcc8ade12))
* **service:** convert Parquet columns for typed columns as Snowflake does ([b1b8bac](https://github.com/yusukensanta/snowmock/commit/b1b8bac8add33eef097f68a78cd711a3e8a0cac1))
* **service:** CREATE VIEW checks its query; tables and views share names ([e525a25](https://github.com/yusukensanta/snowmock/commit/e525a25c7a29169e852373ab57124f4683d10bc5))
* **service:** DDL in two sessions no longer undoes each other ([#486](https://github.com/yusukensanta/snowmock/issues/486)) ([8ff31f8](https://github.com/yusukensanta/snowmock/commit/8ff31f8df2af7c8340f9fee1f33f2ba97f736902))
* **service:** DDL that changes nothing leaves the transaction open ([2c94a0a](https://github.com/yusukensanta/snowmock/commit/2c94a0a44894d88be60e5f0865f25ac242b7ba0c))
* **service:** fail cleanly for a staged file that is removed while it is read ([4850a30](https://github.com/yusukensanta/snowmock/commit/4850a301e55c76978c5468fdb6181e7d14a91ad0))
* **service:** GRANT and REVOKE wait for other DDL ([#494](https://github.com/yusukensanta/snowmock/issues/494)) ([c406c2c](https://github.com/yusukensanta/snowmock/commit/c406c2c6580b533fe0acbedc4b6f2195a4c59a26))
* **service:** read a sequence in a view ([e54b779](https://github.com/yusukensanta/snowmock/commit/e54b779fd3419a7fe002c34b4b75867cc1945912))
* **service:** refuse a JSON value that an OBJECT or ARRAY column does not take ([0e2e24a](https://github.com/yusukensanta/snowmock/commit/0e2e24a8a45076bc6c8190cc3cc5b839ea55b487))
* **service:** refuse DROP DEFAULT on a column added to a table with rows ([3f518ec](https://github.com/yusukensanta/snowmock/commit/3f518ecb443cef23c56e967f7c595d4f2affe94f))
* **service:** refuse MATCH_BY_COLUMN_NAME beside a column list, as recorded ([#470](https://github.com/yusukensanta/snowmock/issues/470)) ([33d1d6d](https://github.com/yusukensanta/snowmock/commit/33d1d6db4077fd64e3e9e7a7ceef144200e8ed5c))
* **service:** ROLLBACK follows a table that was renamed ([#590](https://github.com/yusukensanta/snowmock/issues/590)) ([d646507](https://github.com/yusukensanta/snowmock/commit/d646507635b0f3c95d64c9b6eac97f9c27462588))
* **service:** stages and COPY INTO a table answer as recorded from Snowflake ([#435](https://github.com/yusukensanta/snowmock/issues/435)) ([eb437cc](https://github.com/yusukensanta/snowmock/commit/eb437cc242be9894419770936acdf48bad520c5e))
* **service:** statements that change one table take their turns ([416c008](https://github.com/yusukensanta/snowmock/commit/416c008938ad13857ece37afb6732b1d80aac4df))
* **service:** the remaining differences of COMMENT ON and ALTER VIEW ([2e522f7](https://github.com/yusukensanta/snowmock/commit/2e522f7b51b3d5c4facb0b6f127dae184063343c))
* **service:** TRUNCATE TABLE empties the table's load history ([#410](https://github.com/yusukensanta/snowmock/issues/410)) ([713955a](https://github.com/yusukensanta/snowmock/commit/713955a03499174c0d892dd35593c0d895c59d0e))
* **service:** two COPYs of one file at once load it once ([#585](https://github.com/yusukensanta/snowmock/issues/585)) ([5222d51](https://github.com/yusukensanta/snowmock/commit/5222d5153b21a5b98a4d8f4130d9479b7ce7a5c7))
* **sql:** a column both sides of a USING join have is the left one ([1d88330](https://github.com/yusukensanta/snowmock/commit/1d883302ecfe56a3fe9bb40fb67bea7944254595))
* **sql:** a qualified name past a column called like the qualifier ([2e522f7](https://github.com/yusukensanta/snowmock/commit/2e522f7b51b3d5c4facb0b6f127dae184063343c))
* **sql:** a recursive CTE can name itself in the columns of its recursive part ([a2fde7b](https://github.com/yusukensanta/snowmock/commit/a2fde7bd0c1e7fbeef56542a7104a41e261651f8))
* **sql:** a string beside CURRENT_DATE or TO_DATE in VALUES is a date ([28a4daf](https://github.com/yusukensanta/snowmock/commit/28a4dafb3536db4ea658247f3358047c212fecd8))
* **sql:** a table's full name doesn't read an alias called like it ([c790121](https://github.com/yusukensanta/snowmock/commit/c790121d25628ab82d11297fd8b3f61382e6918b))
* **sql:** ALTER TABLE has one action; ADD and DROP take a list ([416c008](https://github.com/yusukensanta/snowmock/commit/416c008938ad13857ece37afb6732b1d80aac4df))
* **sql:** apply ILIKE and REPLACE of a wildcard ([#503](https://github.com/yusukensanta/snowmock/issues/503)) ([bf9172f](https://github.com/yusukensanta/snowmock/commit/bf9172ff6a4927578690e09ed1a8c646b9222f4f))
* **sql:** BEGIN with a comment before, inside or after it ([#537](https://github.com/yusukensanta/snowmock/issues/537)) ([806f45a](https://github.com/yusukensanta/snowmock/commit/806f45abc4a813be92bdc2593ee46c27afb8f70c))
* **sql:** brackets in a default and blanks in an argument's type ([2e522f7](https://github.com/yusukensanta/snowmock/commit/2e522f7b51b3d5c4facb0b6f127dae184063343c))
* **sql:** CLONE of a file format or a sequence copies it, and of what cannot be cloned fails ([0e2e24a](https://github.com/yusukensanta/snowmock/commit/0e2e24a8a45076bc6c8190cc3cc5b839ea55b487))
* **sql:** CONNECT BY reads its rows once, and works over a subquery in FROM ([2c94a0a](https://github.com/yusukensanta/snowmock/commit/2c94a0a44894d88be60e5f0865f25ac242b7ba0c))
* **sql:** DML doesn't read another table's full name as its own ([dccc8ac](https://github.com/yusukensanta/snowmock/commit/dccc8ac1e97870f0a9ff0372cf2dfa4f95dda747))
* **sql:** DML doesn't take a user's alias for the table it changes ([aff0cab](https://github.com/yusukensanta/snowmock/commit/aff0cab77c99b91ba956ecc9c64b5d753b97b298))
* **sql:** EXCEPT DISTINCT and an OFFSET alone are refused ([4850a30](https://github.com/yusukensanta/snowmock/commit/4850a301e55c76978c5468fdb6181e7d14a91ad0))
* **sql:** GROUP BY keys that differ only by their casts ([9fea358](https://github.com/yusukensanta/snowmock/commit/9fea358b801cab96feb5f818309217e4ac74dc8c))
* **sql:** keep a column default as Snowflake writes it ([dccc8ac](https://github.com/yusukensanta/snowmock/commit/dccc8ac1e97870f0a9ff0372cf2dfa4f95dda747))
* **sql:** keep IGNORE NULLS inside the parentheses of a window function ([416c008](https://github.com/yusukensanta/snowmock/commit/416c008938ad13857ece37afb6732b1d80aac4df))
* **sql:** name repeats in a top-level set operation as Snowflake does ([5d27a53](https://github.com/yusukensanta/snowmock/commit/5d27a53146825d36554ba6574f4a08c50b5d8d20))
* **sql:** OBJECT_CONSTRUCT(*) has only the columns that a * shows ([#538](https://github.com/yusukensanta/snowmock/issues/538)) ([bbd208b](https://github.com/yusukensanta/snowmock/commit/bbd208b289b4dd0e6b3ee1b78b5f2304a85f4e83))
* **sql:** ORDER BY an alias in a subquery or a function sorts by the alias or is refused ([28a4daf](https://github.com/yusukensanta/snowmock/commit/28a4dafb3536db4ea658247f3358047c212fecd8))
* **sql:** ORDER BY sorts by the alias, not by an item that reads its column ([1d88330](https://github.com/yusukensanta/snowmock/commit/1d883302ecfe56a3fe9bb40fb67bea7944254595))
* **sql:** QUALIFY without a FROM, and 000992 without a window function ([e54b779](https://github.com/yusukensanta/snowmock/commit/e54b779fd3419a7fe002c34b4b75867cc1945912))
* **sql:** read a quoted "$1" in a COPY transformation as the field ([656c3c2](https://github.com/yusukensanta/snowmock/commit/656c3c25e12a293545b5a1943c17fbe3f7942373))
* **sql:** read a string beside a timestamp in VALUES, and refuse a subquery there ([2015390](https://github.com/yusukensanta/snowmock/commit/2015390aa61af023949e78275b8279be91980bdd))
* **sql:** refuse a clause after the rows of INSERT ... VALUES ([aff0cab](https://github.com/yusukensanta/snowmock/commit/aff0cab77c99b91ba956ecc9c64b5d753b97b298))
* **sql:** refuse a null treatment inside LAG in an unload too ([c21916b](https://github.com/yusukensanta/snowmock/commit/c21916b33f0d77db6ebaa9b97f6b572487b677c2))
* **sql:** refuse a volatile WITH query that would be computed twice ([aff0cab](https://github.com/yusukensanta/snowmock/commit/aff0cab77c99b91ba956ecc9c64b5d753b97b298))
* **sql:** refuse an unclosed comment and # as Snowflake does ([#587](https://github.com/yusukensanta/snowmock/issues/587)) ([1814361](https://github.com/yusukensanta/snowmock/commit/1814361c1c3af566ed88041b7f3d23682baf4264))
* **sql:** refuse COUNT(DISTINCT *) ([9fea358](https://github.com/yusukensanta/snowmock/commit/9fea358b801cab96feb5f818309217e4ac74dc8c))
* **sql:** refuse EXCEPT ALL and INTERSECT ALL ([2015390](https://github.com/yusukensanta/snowmock/commit/2015390aa61af023949e78275b8279be91980bdd))
* **sql:** refuse INSERT ... BY NAME, a syntax error on Snowflake ([#469](https://github.com/yusukensanta/snowmock/issues/469)) ([cd01f9f](https://github.com/yusukensanta/snowmock/commit/cd01f9f3640c7c959508604786b921a0b22caa3e))
* **sql:** refuse the clauses of other databases on INSERT, UPDATE and DELETE ([2a920d5](https://github.com/yusukensanta/snowmock/commit/2a920d5d63466be7eb00020db97953ebe64536d7))
* **sql:** refuse the clauses that the engine would drop ([#400](https://github.com/yusukensanta/snowmock/issues/400)) ([9213fee](https://github.com/yusukensanta/snowmock/commit/9213fee7e9fb99f1c4e840374fe768de0ba7c13b))
* **sql:** refuse the row limits and set operators that Snowflake refuses ([b1b8bac](https://github.com/yusukensanta/snowmock/commit/b1b8bac8add33eef097f68a78cd711a3e8a0cac1))
* **sql:** REGEXP_INSTR is NUMBER(18,0); LAG refuses a clause inside ([5d27a53](https://github.com/yusukensanta/snowmock/commit/5d27a53146825d36554ba6574f4a08c50b5d8d20))
* **sql:** string and binary lengths above 255 ([#526](https://github.com/yusukensanta/snowmock/issues/526)) ([b1e5a16](https://github.com/yusukensanta/snowmock/commit/b1e5a16ba01a8e7206859a5e8eb5f8a69328a985))
* **sql:** tables inside a LATERAL get names of their own ([a2fde7b](https://github.com/yusukensanta/snowmock/commit/a2fde7bd0c1e7fbeef56542a7104a41e261651f8))
* **sql:** the key of a USING join, and the forms of a date part, are one expression ([2e522f7](https://github.com/yusukensanta/snowmock/commit/2e522f7b51b3d5c4facb0b6f127dae184063343c))
* **sql:** two sources of one FROM with one name are 002027 ([1d88330](https://github.com/yusukensanta/snowmock/commit/1d883302ecfe56a3fe9bb40fb67bea7944254595))
* **sql:** UNION BY NAME keeps the columns of its right side everywhere ([#557](https://github.com/yusukensanta/snowmock/issues/557)) ([490e3c7](https://github.com/yusukensanta/snowmock/commit/490e3c7acba0fc7bb7eceaf611454264b0ae15b4))
* **sql:** UPDATE and MERGE refuse their own columns and aggregates as Snowflake does ([e525a25](https://github.com/yusukensanta/snowmock/commit/e525a25c7a29169e852373ab57124f4683d10bc5))
* **sql:** WITH names mean what they do on Snowflake ([e525a25](https://github.com/yusukensanta/snowmock/commit/e525a25c7a29169e852373ab57124f4683d10bc5))
* **storage:** a stage can have a file and a directory of one name ([#498](https://github.com/yusukensanta/snowmock/issues/498)) ([9aa8725](https://github.com/yusukensanta/snowmock/commit/9aa8725c809721620d49eecd7fc6e8a10241d365))
* **storage:** read Parquet times and timestamps as Snowflake does, by default and in INFER_SCHEMA ([656c3c2](https://github.com/yusukensanta/snowmock/commit/656c3c25e12a293545b5a1943c17fbe3f7942373))
* **storage:** unloaded times and timestamps are read back as such ([0e2e24a](https://github.com/yusukensanta/snowmock/commit/0e2e24a8a45076bc6c8190cc3cc5b839ea55b487))
* types of counts, SUM and casts of paths, and the syntax of TRIM ([2c94a0a](https://github.com/yusukensanta/snowmock/commit/2c94a0a44894d88be60e5f0865f25ac242b7ba0c))


### Performance Improvements

* **exec:** plan a DECODE nested in its first argument once per level ([cd0572d](https://github.com/yusukensanta/snowmock/commit/cd0572dbe3b06f5380af39a9b6c86b594950d539))
* **exec:** plan a long chain of || in a fraction of a second ([#580](https://github.com/yusukensanta/snowmock/issues/580)) ([ab582cf](https://github.com/yusukensanta/snowmock/commit/ab582cf3c752b76b6373fb7f09470a89e1944bf4))
* **exec:** plan a long IN list in time proportional to its length ([e54b779](https://github.com/yusukensanta/snowmock/commit/e54b779fd3419a7fe002c34b4b75867cc1945912))
* **exec:** plan long chains of arithmetic faster ([656c3c2](https://github.com/yusukensanta/snowmock/commit/656c3c25e12a293545b5a1943c17fbe3f7942373))
* **exec:** plan nested CEIL and FLOOR of a FLOAT once per level ([a2fde7b](https://github.com/yusukensanta/snowmock/commit/a2fde7bd0c1e7fbeef56542a7104a41e261651f8))
* **exec:** plan NVL and COALESCE nested in a WHERE once per level ([c790121](https://github.com/yusukensanta/snowmock/commit/c790121d25628ab82d11297fd8b3f61382e6918b))
* **sql:** compile the walk over the syntax tree once ([dccc8ac](https://github.com/yusukensanta/snowmock/commit/dccc8ac1e97870f0a9ff0372cf2dfa4f95dda747))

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
