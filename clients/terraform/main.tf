# End-to-end check (#54): the Snowflake Terraform provider against snowmock.
# run.sh applies this, expects a second plan to report no changes, makes two
# changes outside Terraform and expects the plan to show exactly that drift.

terraform {
  required_version = ">= 1.6"
  required_providers {
    snowflake = {
      source  = "snowflakedb/snowflake"
      version = "2.25.0"
    }
  }
}

variable "port" {
  description = "Port snowmock listens on (set by run.sh)."
  type        = number
}

# Credentials come from the environment (SNOWFLAKE_USER / SNOWFLAKE_PASSWORD);
# snowmock accepts any.
provider "snowflake" {
  organization_name = "SNOWMOCK"
  account_name      = "E2E"
  role              = "SYSADMIN"
  host              = "127.0.0.1"
  port              = var.port
  protocol          = "http"
}

resource "snowflake_warehouse" "etl" {
  name                = "TF_E2E_WH"
  warehouse_size      = "XSMALL"
  auto_suspend        = 60
  initially_suspended = true
  comment             = "managed by the snowmock e2e test"
}

resource "snowflake_account_role" "reader" {
  name    = "TF_E2E_ROLE"
  comment = "managed by the snowmock e2e test"
}

resource "snowflake_user" "bot" {
  name              = "TF_E2E_USER"
  default_role      = snowflake_account_role.reader.name
  default_warehouse = snowflake_warehouse.etl.name
  comment           = "managed by the snowmock e2e test"
}

# Grants. Their database and tables are made by run.sh, outside Terraform, so
# that only the grant resources are tested here.
locals {
  schema = "\"TF_E2E_DB\".\"PUBLIC\""
}

resource "snowflake_account_role" "parent" {
  name    = "TF_E2E_PARENT"
  comment = "managed by the snowmock e2e test"
}

resource "snowflake_grant_account_role" "to_role" {
  role_name        = snowflake_account_role.reader.name
  parent_role_name = snowflake_account_role.parent.name
}

resource "snowflake_grant_account_role" "to_user" {
  role_name = snowflake_account_role.reader.name
  user_name = snowflake_user.bot.name
}

resource "snowflake_grant_privileges_to_account_role" "account" {
  account_role_name = snowflake_account_role.reader.name
  privileges        = ["MONITOR USAGE"]
  on_account        = true
}

resource "snowflake_grant_privileges_to_account_role" "warehouse" {
  account_role_name = snowflake_account_role.reader.name
  privileges        = ["OPERATE", "USAGE"]
  on_account_object {
    object_type = "WAREHOUSE"
    object_name = snowflake_warehouse.etl.name
  }
}

resource "snowflake_grant_privileges_to_account_role" "database" {
  account_role_name = snowflake_account_role.reader.name
  all_privileges    = true
  on_account_object {
    object_type = "DATABASE"
    object_name = "TF_E2E_DB"
  }
}

resource "snowflake_grant_privileges_to_account_role" "schema" {
  account_role_name = snowflake_account_role.reader.name
  privileges        = ["CREATE TABLE", "USAGE"]
  with_grant_option = true
  on_schema {
    schema_name = local.schema
  }
}

resource "snowflake_grant_privileges_to_account_role" "table" {
  account_role_name = snowflake_account_role.reader.name
  privileges        = ["INSERT", "SELECT"]
  on_schema_object {
    object_type = "TABLE"
    object_name = "${local.schema}.\"T\""
  }
}

resource "snowflake_grant_privileges_to_account_role" "all_tables" {
  account_role_name = snowflake_account_role.parent.name
  privileges        = ["SELECT"]
  on_schema_object {
    all {
      object_type_plural = "TABLES"
      in_schema          = local.schema
    }
  }
}

resource "snowflake_grant_privileges_to_account_role" "future_tables" {
  account_role_name = snowflake_account_role.parent.name
  privileges        = ["SELECT"]
  on_schema_object {
    future {
      object_type_plural = "TABLES"
      in_schema          = local.schema
    }
  }
}

# In a schema of its own: `all_tables` would grant on it at the same time.
resource "snowflake_grant_ownership" "table" {
  account_role_name   = snowflake_account_role.reader.name
  outbound_privileges = "COPY"
  on {
    object_type = "TABLE"
    object_name = "\"TF_E2E_DB\".\"OWNED\".\"T\""
  }
}

# A database role, its privileges inside its database, and who holds it (#433).
resource "snowflake_database_role" "reader" {
  database = "TF_E2E_DB"
  name     = "TF_E2E_DB_ROLE"
  comment  = "managed by the snowmock e2e test"
}

resource "snowflake_grant_privileges_to_database_role" "table" {
  database_role_name = snowflake_database_role.reader.fully_qualified_name
  privileges         = ["SELECT"]
  on_schema_object {
    object_type = "TABLE"
    object_name = "${local.schema}.\"T\""
  }
}

resource "snowflake_grant_privileges_to_database_role" "schema" {
  database_role_name = snowflake_database_role.reader.fully_qualified_name
  privileges         = ["USAGE"]
  on_schema {
    schema_name = local.schema
  }
}

resource "snowflake_grant_database_role" "to_role" {
  database_role_name = snowflake_database_role.reader.fully_qualified_name
  parent_role_name   = snowflake_account_role.parent.name
}
