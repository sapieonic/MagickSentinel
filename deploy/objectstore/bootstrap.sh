#!/bin/sh
# Creates the audio bucket and the credential the gateway and the pipeline use on it.
#
# Runs once per `up`, in the `objectstore-init` service, and changes nothing when both
# already exist. `/bin/sh` because the versitygw image is BusyBox-based.
#
# WHY A SECOND CREDENTIAL. The root one can delete the bucket. In a product whose claim
# is that every call is monitored and retained, a compromised worker holding it could
# destroy the evidence, and it would look like a retention bug. So root owns the bucket
# and stays in this container. The application is granted read and write on it: it can
# put, get, list and delete objects (retention.py has to delete audio), and it cannot
# delete the bucket, change who may read it, or create another. deploy/smoke/run.sh
# checks those refusals against the running store.
#
# Not configured here, because each would decide an open question by accident: object
# lock and lifecycle expiry (OPEN-6, retention periods) and encryption keys (OPEN-4,
# residency). The store writes plain files, so encrypt the disk under the volume.
set -eu

: "${ADMIN_ENDPOINT_URL:?}" "${ADMIN_ACCESS_KEY_ID:?}" "${ADMIN_SECRET_ACCESS_KEY:?}" "${ADMIN_REGION:?}"
: "${SENTINEL_S3_BUCKET:?}" "${SENTINEL_S3_ACCESS_KEY:?}" "${SENTINEL_S3_SECRET_KEY:?}"

if versitygw admin list-users | grep -qF "$SENTINEL_S3_ACCESS_KEY"; then
  # The secret in .env is the truth, so changing it there and running `up` rotates it.
  versitygw admin update-user --access "$SENTINEL_S3_ACCESS_KEY" --secret "$SENTINEL_S3_SECRET_KEY"
else
  versitygw admin create-user --access "$SENTINEL_S3_ACCESS_KEY" --secret "$SENTINEL_S3_SECRET_KEY" --role user
fi

if ! versitygw admin list-buckets | grep -qF "$SENTINEL_S3_BUCKET"; then
  versitygw admin create-bucket --bucket "$SENTINEL_S3_BUCKET" --owner "$ADMIN_ACCESS_KEY_ID" \
    --create-bucket-configuration "LocationConstraint=$ADMIN_REGION" \
    --object-ownership BucketOwnerPreferred \
    --grant-read "$SENTINEL_S3_ACCESS_KEY" --grant-write "$SENTINEL_S3_ACCESS_KEY"
fi
echo "objectstore-init: bucket $SENTINEL_S3_BUCKET ready for $SENTINEL_S3_ACCESS_KEY"
