# End-to-end check (#54): the Snowflake Terraform provider against snowmock.
# run.sh applies this, expects a second plan to report no changes, makes one
# change outside Terraform and expects the plan to show exactly that drift.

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
