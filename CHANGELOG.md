# Changelog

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
