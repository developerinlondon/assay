use crate::{answering, refused, run, sent};

const S3: &str = r#"local c = require("assay.s3").client({ endpoint = BASE, region = "us-east-1",
    access_key = "dummy", secret_key = "dummy" })"#;
const AWS_S3: &str = r#"local c = require("assay.aws.s3").client({ endpoint = BASE,
    region = "us-east-1", access_key = "dummy", secret_key = "dummy" })"#;

#[tokio::test]
async fn s3_bucket_names_are_validated() {
    refused(
        S3,
        "invalid bucket",
        &[
            r#"c.objects:get("..", "k")"#,
            r#"c.objects:delete("b/x?y=", "k")"#,
            r#"c.objects:list("b?delete=")"#,
            r#"c.buckets:delete("a/b")"#,
            r#"c.objects:copy("..", "k", "b", "k")"#,
        ],
    )
    .await;
    refused(
        AWS_S3,
        "invalid bucket",
        &[r#"c:list_objects("../x")"#, r#"c:head_object("..", "k")"#],
    )
    .await;
}

#[tokio::test]
async fn s3_keys_cannot_move_up_the_path() {
    let calls = [
        r#"c.objects:delete("b", "..")"#,
        r#"c.objects:delete("b", "a/../../x")"#,
        r#"c.objects:put("b", "./x", "body")"#,
        r#"c.objects:copy("b", "a/..", "b", "k")"#,
    ];
    refused(S3, "url.segment", &calls).await;
    refused(AWS_S3, "url.segment", &[r#"c:head_object("b", "a/../x")"#]).await;
}

#[tokio::test]
async fn s3_max_keys_is_a_number_in_range() {
    let calls = [
        r#"c.objects:list("b", { max_keys = "1&delete=" })"#,
        r#"c.objects:list("b", { max_keys = 1001 })"#,
    ];
    refused(S3, "", &calls).await;
    refused(
        AWS_S3,
        "",
        &[r#"c:list_objects("b", { max_keys = "1&x=1" })"#],
    )
    .await;
}

#[tokio::test]
async fn s3_keys_with_odd_characters_are_encoded() {
    for setup in [
        format!("{S3} c.objects:get('my.bucket', 'dir/My file?v=#1..txt')"),
        format!("{AWS_S3} c:head_object('my.bucket', 'dir/My file?v=#1..txt')"),
    ] {
        let server = answering(serde_json::json!({})).await;
        run(&server, &setup).await;
        assert_eq!(
            sent(&server).await,
            ["GET /my.bucket/dir/My%20file%3Fv%3D%231..txt"]
        );
    }
}
