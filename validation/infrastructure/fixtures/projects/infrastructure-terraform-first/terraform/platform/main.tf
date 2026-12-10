# The team's existing Terraform root. Terraform stays its owner: Axiom reads
# it (reference mode) and never applies to it. Synthetic; no real project.
terraform {
  required_providers {
    google = { source = "hashicorp/google" }
  }
}

variable "project" {
  type = string
}

variable "region" {
  type    = string
  default = "asia-southeast1"
}

provider "google" {
  project = var.project
  region  = var.region
}

resource "google_storage_bucket" "uploads" {
  name                        = "example-shop-uploads"
  location                    = "ASIA-SOUTHEAST1"
  uniform_bucket_level_access = true
  public_access_prevention    = "enforced"

  versioning {
    enabled = true
  }

  labels = {
    team = "shop"
  }
}

resource "google_secret_manager_secret" "payment" {
  secret_id = "payment-key"

  replication {
    auto {}
  }
}

resource "google_service_account" "api" {
  account_id   = "shop-api"
  display_name = "Shop API"
}

resource "google_storage_bucket_iam_member" "api_uploads" {
  bucket = google_storage_bucket.uploads.name
  role   = "roles/storage.objectAdmin"
  member = "serviceAccount:${google_service_account.api.email}"
}

resource "google_pubsub_topic" "audit" {
  name = "shop-audit"
}
