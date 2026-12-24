#!/bin/sh

test_description='HTTP 429 with a Retry-After of zero, without asking for a libcurl version'

. ./test-lib.sh

. "$TEST_DIRECTORY"/lib-httpd.sh

start_httpd

test_expect_success 'setup' '
	test_commit initial &&
	git clone --bare . "$HTTPD_DOCUMENT_ROOT_PATH/repo.git"
'

test_expect_success 'Retry-After: 0 retries at once instead of after http.retryAfter' '
	test_config http.maxRetries 3 &&
	test_config http.retryAfter 30 &&
	start=$(test-tool date getnanos) &&
	GIT_TRACE2_EVENT="$(pwd)/trace-retry-zero.event" \
		git ls-remote "$HTTPD_URL/http_429/retry-after-zero/0/repo.git" >output 2>err &&
	duration=$(test-tool date getnanos $start) &&
	test "${duration%.*}" -lt 15 &&
	test_grep "refs/heads/" output &&
	test_grep ! -i "waiting.*retry" err &&
	test_grep "\"key\":\"http/429-retry-after\",\"value\":\"0\"" trace-retry-zero.event
'

test_done
