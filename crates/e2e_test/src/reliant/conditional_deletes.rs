// Copyright 2024 RustFS Team
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

#![cfg(test)]

use aws_config::meta::region::RegionProviderChain;
use aws_sdk_s3::Client;
use aws_sdk_s3::config::{Credentials, Region};
use aws_sdk_s3::error::SdkError;
use aws_sdk_s3::types::{BucketVersioningStatus, VersioningConfiguration};
use bytes::Bytes;
use serial_test::serial;
use std::error::Error;

const ENDPOINT: &str = "http://localhost:9000";
const ACCESS_KEY: &str = "rustfsadmin";
const SECRET_KEY: &str = "rustfsadmin";
const BUCKET: &str = "api-test";
const VERSIONED_BUCKET: &str = "api-test-versioned-deletes";

async fn create_aws_s3_client() -> Result<Client, Box<dyn Error>> {
    let region_provider = RegionProviderChain::default_provider().or_else(Region::new("us-east-1"));
    let shared_config = aws_config::defaults(aws_config::BehaviorVersion::latest())
        .region(region_provider)
        .credentials_provider(Credentials::new(ACCESS_KEY, SECRET_KEY, None, None, "static"))
        .endpoint_url(ENDPOINT)
        .load()
        .await;

    let client = Client::from_conf(
        aws_sdk_s3::Config::from(&shared_config)
            .to_builder()
            .force_path_style(true)
            .build(),
    );
    Ok(client)
}

/// Setup test bucket, creating it if it doesn't exist
async fn setup_test_bucket(client: &Client, bucket: &str) -> Result<(), Box<dyn Error>> {
    match client.create_bucket().bucket(bucket).send().await {
        Ok(_) => {}
        Err(SdkError::ServiceError(e)) => {
            let e = e.into_err();
            let error_code = e.meta().code().unwrap_or("");
            if !error_code.eq("BucketAlreadyExists") && !error_code.eq("BucketAlreadyOwnedByYou") {
                return Err(e.into());
            }
        }
        Err(e) => {
            return Err(e.into());
        }
    }
    Ok(())
}

/// Generate test data of specified size
fn generate_test_data(size: usize) -> Vec<u8> {
    let pattern = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
    let mut data = Vec::with_capacity(size);
    for i in 0..size {
        data.push(pattern[i % pattern.len()]);
    }
    data
}

/// Upload an object and return its ETag
async fn upload_object_with_metadata(client: &Client, bucket: &str, key: &str, data: &[u8]) -> Result<String, Box<dyn Error>> {
    let response = client
        .put_object()
        .bucket(bucket)
        .key(key)
        .body(Bytes::from(data.to_vec()).into())
        .send()
        .await?;

    let etag = response.e_tag().unwrap_or("").to_string();
    Ok(etag)
}

/// Cleanup test objects from bucket (best-effort; on versioned buckets this
/// creates delete markers rather than removing versions).
async fn cleanup_objects(client: &Client, bucket: &str, keys: &[&str]) {
    for key in keys {
        let _ = client.delete_object().bucket(bucket).key(*key).send().await;
    }
}

/// Generate unique test object key
fn generate_test_key(prefix: &str) -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let timestamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
    format!("{prefix}-{timestamp}")
}

#[tokio::test]
#[serial]
#[ignore = "requires running RustFS server at localhost:9000"]
async fn test_conditional_delete_happy_path() -> Result<(), Box<dyn std::error::Error>> {
    let client = create_aws_s3_client().await?;
    setup_test_bucket(&client, BUCKET).await?;

    let test_key = generate_test_key("conditional-delete-ok");
    let data = generate_test_data(1024);
    let etag = upload_object_with_metadata(&client, BUCKET, &test_key, &data).await?;

    let response = client
        .delete_object()
        .bucket(BUCKET)
        .key(&test_key)
        .if_match(&etag)
        .send()
        .await;
    assert!(response.is_ok(), "DELETE with matching If-Match should succeed");

    let head = client.head_object().bucket(BUCKET).key(&test_key).send().await;
    assert!(head.is_err(), "HEAD after successful DELETE should fail");

    Ok(())
}

#[tokio::test]
#[serial]
#[ignore = "requires running RustFS server at localhost:9000"]
async fn test_conditional_delete_mismatch_is_412() -> Result<(), Box<dyn std::error::Error>> {
    let client = create_aws_s3_client().await?;
    setup_test_bucket(&client, BUCKET).await?;

    let test_key = generate_test_key("conditional-delete-mismatch");
    let data = generate_test_data(1024);
    upload_object_with_metadata(&client, BUCKET, &test_key, &data).await?;

    let fake_etag = "\"fake-etag-should-not-match\"";
    let response = client
        .delete_object()
        .bucket(BUCKET)
        .key(&test_key)
        .if_match(fake_etag)
        .send()
        .await;

    assert!(response.is_err(), "DELETE with non-matching If-Match should fail");
    if let Err(e) = response {
        if let SdkError::ServiceError(e) = e {
            let e = e.into_err();
            let error_code = e.meta().code().unwrap_or("");
            assert_eq!("PreconditionFailed", error_code);
        } else {
            panic!("Unexpected error: {e:?}");
        }
    }

    // Object must survive the failed conditional DELETE.
    let head = client.head_object().bucket(BUCKET).key(&test_key).send().await;
    assert!(head.is_ok(), "object should survive failed conditional DELETE");

    cleanup_objects(&client, BUCKET, &[&test_key]).await;
    Ok(())
}

#[tokio::test]
#[serial]
#[ignore = "requires running RustFS server at localhost:9000"]
async fn test_conditional_delete_missing_is_404() -> Result<(), Box<dyn std::error::Error>> {
    let client = create_aws_s3_client().await?;
    setup_test_bucket(&client, BUCKET).await?;

    let key = generate_test_key("conditional-delete-missing");
    // Defensive: ensure the key does not exist (timestamped key should be unique already).
    cleanup_objects(&client, BUCKET, &[&key]).await;

    let response = client
        .delete_object()
        .bucket(BUCKET)
        .key(&key)
        .if_match("\"any-etag\"")
        .send()
        .await;

    assert!(response.is_err(), "DELETE with If-Match on missing key should fail");
    if let Err(e) = response {
        if let SdkError::ServiceError(e) = e {
            let e = e.into_err();
            let error_code = e.meta().code().unwrap_or("");
            assert_eq!("NoSuchKey", error_code);
        } else {
            panic!("Unexpected error: {e:?}");
        }
    }

    Ok(())
}

#[tokio::test]
#[serial]
#[ignore = "requires running RustFS server at localhost:9000"]
async fn test_conditional_delete_wildcard_matches_live() -> Result<(), Box<dyn std::error::Error>> {
    let client = create_aws_s3_client().await?;
    setup_test_bucket(&client, BUCKET).await?;

    let test_key = generate_test_key("conditional-delete-wildcard");
    let data = generate_test_data(512);
    upload_object_with_metadata(&client, BUCKET, &test_key, &data).await?;

    let response = client
        .delete_object()
        .bucket(BUCKET)
        .key(&test_key)
        .if_match("*")
        .send()
        .await;
    assert!(response.is_ok(), "DELETE with If-Match: * on live object should succeed");

    let head = client.head_object().bucket(BUCKET).key(&test_key).send().await;
    assert!(head.is_err(), "HEAD after successful DELETE should fail");

    Ok(())
}

#[tokio::test]
#[serial]
#[ignore = "requires running RustFS server at localhost:9000"]
async fn test_conditional_delete_concurrent_race() -> Result<(), Box<dyn std::error::Error>> {
    let client = create_aws_s3_client().await?;
    setup_test_bucket(&client, BUCKET).await?;

    let test_key = generate_test_key("conditional-delete-race");
    let data = generate_test_data(512);
    let etag = upload_object_with_metadata(&client, BUCKET, &test_key, &data).await?;

    // Fire 10 concurrent DELETEs with the same valid If-Match. Exactly one should
    // hit the matching-ETag window; the rest either lose the race on the ETag
    // (412) or observe the object already gone (404).
    let handles: Vec<_> = (0..10)
        .map(|_| {
            let c = client.clone();
            let k = test_key.clone();
            let e = etag.clone();
            tokio::spawn(async move { c.delete_object().bucket(BUCKET).key(&k).if_match(&e).send().await })
        })
        .collect();

    let results = futures::future::join_all(handles).await;

    let mut success_count = 0;
    let mut failure_count = 0;
    for result in results {
        let sdk_result = result.expect("spawned task panicked");
        match sdk_result {
            Ok(_) => success_count += 1,
            Err(SdkError::ServiceError(service_err)) => {
                let service_err = service_err.into_err();
                let code = service_err.meta().code().unwrap_or("");
                assert!(
                    code == "PreconditionFailed" || code == "NoSuchKey",
                    "unexpected error code in race: {code}"
                );
                failure_count += 1;
            }
            Err(other) => panic!("unexpected SDK error in race: {other:?}"),
        }
    }

    assert_eq!(success_count, 1, "exactly one concurrent DELETE should succeed");
    assert_eq!(failure_count, 9, "remaining nine DELETEs should fail with 412 or 404");

    Ok(())
}

#[tokio::test]
#[serial]
#[ignore = "requires running RustFS server at localhost:9000"]
async fn test_conditional_delete_versioned_bucket_current_version() -> Result<(), Box<dyn std::error::Error>> {
    let client = create_aws_s3_client().await?;

    // Dedicated bucket so enabling versioning doesn't contaminate other tests.
    setup_test_bucket(&client, VERSIONED_BUCKET).await?;
    client
        .put_bucket_versioning()
        .bucket(VERSIONED_BUCKET)
        .versioning_configuration(
            VersioningConfiguration::builder()
                .status(BucketVersioningStatus::Enabled)
                .build(),
        )
        .send()
        .await?;

    let test_key = generate_test_key("conditional-delete-versioned");
    let data_v1 = generate_test_data(512);
    let data_v2 = generate_test_data(1024);

    let etag_v1 = upload_object_with_metadata(&client, VERSIONED_BUCKET, &test_key, &data_v1).await?;
    let etag_v2 = upload_object_with_metadata(&client, VERSIONED_BUCKET, &test_key, &data_v2).await?;
    assert_ne!(etag_v1, etag_v2, "ETags should differ between versions");

    // If-Match against the old version's ETag should 412 — AWS scopes conditional
    // DELETE to the current version only.
    let stale = client
        .delete_object()
        .bucket(VERSIONED_BUCKET)
        .key(&test_key)
        .if_match(&etag_v1)
        .send()
        .await;
    assert!(stale.is_err(), "DELETE with stale-version ETag should fail");
    if let Err(e) = stale {
        if let SdkError::ServiceError(e) = e {
            let e = e.into_err();
            let error_code = e.meta().code().unwrap_or("");
            assert_eq!("PreconditionFailed", error_code);
        } else {
            panic!("Unexpected error: {e:?}");
        }
    }

    // If-Match against the current version's ETag should succeed. The delete
    // produces a delete marker; the object's prior versions remain in place.
    let current = client
        .delete_object()
        .bucket(VERSIONED_BUCKET)
        .key(&test_key)
        .if_match(&etag_v2)
        .send()
        .await;
    assert!(current.is_ok(), "DELETE with current-version ETag should succeed");

    Ok(())
}

#[tokio::test]
#[serial]
#[ignore = "requires running RustFS server at localhost:9000"]
async fn test_conditional_delete_missing_version_is_404() -> Result<(), Box<dyn std::error::Error>> {
    let client = create_aws_s3_client().await?;
    setup_test_bucket(&client, VERSIONED_BUCKET).await?;
    client
        .put_bucket_versioning()
        .bucket(VERSIONED_BUCKET)
        .versioning_configuration(
            VersioningConfiguration::builder()
                .status(BucketVersioningStatus::Enabled)
                .build(),
        )
        .send()
        .await?;

    let test_key = generate_test_key("conditional-delete-missing-version");
    // Valid UUID that was never a version of any object in this bucket.
    // When If-Match targets a non-existent specific version, AWS surfaces
    // NoSuchVersion (404), not NoSuchKey or PreconditionFailed.
    let nonexistent_version = "00000000-0000-0000-0000-000000000001";

    let response = client
        .delete_object()
        .bucket(VERSIONED_BUCKET)
        .key(&test_key)
        .version_id(nonexistent_version)
        .if_match("\"any-etag\"")
        .send()
        .await;

    assert!(response.is_err(), "DELETE with If-Match on missing version should fail");
    if let Err(e) = response {
        if let SdkError::ServiceError(e) = e {
            let e = e.into_err();
            let error_code = e.meta().code().unwrap_or("");
            assert_eq!("NoSuchVersion", error_code);
        } else {
            panic!("Unexpected error: {e:?}");
        }
    }

    Ok(())
}
