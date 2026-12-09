# Synthetic Terraform root for the reference-mode sandbox (IF7 A-T11).
terraform {
  required_providers {
    aws = { source = "hashicorp/aws" }
  }
}

provider "aws" {
  region = "eu-west-1"
}

resource "aws_s3_bucket" "uploads" {
  bucket        = "acme-shop-uploads"
  force_destroy = true
  tags = {
    team = "shop"
  }
}

resource "aws_s3_bucket_versioning" "uploads" {
  bucket = aws_s3_bucket.uploads.id
  versioning_configuration {
    status = "Enabled"
  }
}

resource "aws_sqs_queue" "jobs" {
  name                       = "acme-shop-jobs"
  visibility_timeout_seconds = 45
}

resource "aws_cloudwatch_log_group" "api" {
  name              = "/acme/shop/api"
  retention_in_days = 14
}
