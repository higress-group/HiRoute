"""Native failed-request retry through the real Gateway, writer and public readers."""
import http.client
import json
from pathlib import Path
import sys
import time

from decision_services_product import native_history_decisions
from model_connections_product import MODEL, NATIVE_TOKEN, NativeUpstream, save_native_source
from observation_content_fault_product import (
    activity_database, complete_content, content_nacks, durable_gaps, wait_for,
)
from publication_process import configure_model_settings_v2
from publication_product import Product, encoded
from usage_query_gateway_product import publish_plan, reader_busy


def rows(product, sql, values=()):
    with activity_database(product) as db:
        return db.execute(sql, values).fetchall()


def send(product, messages, turn, failed=False, session='native-content-retry', captured=True,
         hermes=False):
    prior = {row[0] for row in rows(product, 'SELECT request_id FROM logical_requests')}
    client = http.client.HTTPConnection('127.0.0.1', product.port, timeout=30)
    try:
        headers = {
                'Content-Type': 'application/json',
                'X-HiRoute-Token': product.bearer(product.agent_connection),
                'session-id': session, 'thread-id': session,
                'user-agent': 'codex_exec/0.147.0 (fixture)',
                'x-codex-turn-metadata': encoded({
                    'session_id': session, 'thread_id': session,
                    'turn_id': turn, 'request_kind': 'turn'}).decode(),
            }
        if hermes:
            headers = {'Content-Type': 'application/json',
                'X-HiRoute-Token': product.bearer(product.agent_connection),
                'X-Hermes-Session-Id': session, 'X-HiRoute-Agent': 'hermes',
                'X-HiRoute-Routing-Context': encoded({
                    'version': 2, 'agent': 'hermes', 'session_id': session, 'purpose': 'main',
                    'turn_id': turn, 'input': {'kind': 'observed_batch', 'event_id': turn}}).decode()}
        body = {'model': product.model_alias, 'input': messages, 'stream': False}
        if hermes:
            body['tools'] = [{'type': 'function', 'name': 'native_probe',
                              'parameters': {'type': 'object'}}]
        client.request('POST', '/v1/responses', encoded(body), headers)
        response = client.getresponse()
        raw = response.read()
        product.outputs.append(raw)
        assert (response.status != 200) if failed else (response.status == 200), raw
    finally:
        client.close()
    result = []

    def finished():
        result[:] = [row[0] for row in rows(product,
            'SELECT request_id FROM logical_requests WHERE finished_at_ms IS NOT NULL')
            if row[0] not in prior]
        return len(result) == 1

    wait_for(finished, 'native request receipt did not persist')
    request_id = result[0]
    if captured:
        wait_for(lambda: rows(product,
            "SELECT 1 FROM conversation_content_streams_v2 WHERE request_id=? "
            "AND direction='request_input' AND state='finish' AND completeness='complete'",
            (request_id,)), 'native input capture did not complete')
    return request_id


def query(product, view, value):
    payload = {'schema': 'hiroute.observation.query/v2', 'read_failure_details': True,
               'intent': {'view': view, 'query': value}}
    deadline = time.monotonic() + 5
    while True:
        code, envelope = product.public_cli('sessions show', payload, success=False)
        if not reader_busy(code, envelope):
            assert code == 0, ('sessions show', view, envelope)
            return envelope['data']
        delay = envelope['error']['observation_read']['retry_after_ms'] / 1000
        assert time.monotonic() + delay <= deadline, ('sessions show', view, envelope)
        time.sleep(delay)


def indexed_content(product, request_id, content_id):
    # Capture completion and a readable catalog do not imply a published index,
    # particularly while a restarted daemon is rebuilding unfinished sources.
    wait_for(lambda: rows(product,
        "SELECT 1 FROM observation_text_index_v2 i JOIN content_instances_v2 c "
        "ON c.workspace_id=i.workspace AND c.content_blob_digest=i.digest "
        "WHERE c.request_id=? AND c.content_id=? AND i.state='ready'",
        (request_id, content_id)), 'native input text index did not become ready')
    return query(product, 'content', {'request_id': request_id, 'content_id': content_id,
                                      'cursor': None})


def catalog(product, request_id):
    return query(product, 'catalog', {'request_id': request_id, 'limit': 200,
        'cursor': None, 'include_input_selection': True, 'include_semantic_metadata': True})


def verify_carried_input_source(product):
    """Archive provenance survives response-association loss, independently of retry."""
    session = 'native-carried-input-source'
    messages = [{'role': 'user', 'content': 'Preserve this original input occurrence.'}]
    first = send(product, messages, 'source-A', session=session)
    original = catalog(product, first)
    source = [c for c in original['contents'] if c['direction'] == 'request_input'
              and c['role'] == 'user']
    assert len(source) == 1 and source[0]['state'] == 'complete', original
    expected = {'source_request_id': first,
                'message_occurrence_id': source[0]['message_occurrence_id']}
    requests = [first]
    last = None
    for step in range(3):
        # This output was never accepted: the original input prefix remains
        # exact, but response continuity must fail and open an independent stage.
        messages.append({'role': 'assistant', 'content': f'Unmatched output {step}'})
        current = send(product, messages, 'source-A', session=session)
        requests.append(current)
        wait_for(lambda: complete_content(product, current), 'carried source capture incomplete')
        last = catalog(product, current)
        assert not last['roots_partial'] and last['input_anchor'] == expected, last
        assert not [c for c in last['contents'] if c['direction'] == 'request_input'], last
    placeholders = ','.join('?' for _ in requests)
    def stages():
        return rows(product, 'SELECT agent_turn_id FROM observation_analysis_turns_v1 '
                    f'WHERE request_id IN ({placeholders})', requests)

    wait_for(lambda: len(stages()) == len(requests), 'semantic stage admissions did not persist')
    assert len({row[0] for row in stages()}) == 4, \
        'archive source identity merged unrelated execution stages'
    product.stop()
    product.start()
    assert catalog(product, requests[-1]) == last, 'carried source changed after reopen'
    text = indexed_content(product, first, source[0]['content_id'])
    assert text['state'] == 'available', text
    assert ''.join(chunk['text'] for chunk in text['chunks']) == messages[0]['content']
    # Identical text is a distinct occurrence at a genuinely appended input.
    messages.append({'role': 'user', 'content': messages[0]['content']})
    following = send(product, messages, 'source-B', session=session)
    wait_for(lambda: complete_content(product, following), 'new input capture incomplete')
    page = catalog(product, following)
    assert not page['roots_partial'] and page['input_anchor'] != expected, page
    return {'carried_source_requests': len(requests), 'independent_stages': 4,
            'carried_source_reopened': True, 'repeated_input_is_distinct': True}


def verify_hermes_long_input_source(product, upstream, decisions):
    """Controlled Hermes v2 metadata through the real writer and authorized reader."""
    session = 'hermes-retained-long-history'
    messages = [message for index in range(50) for message in (
        {'role': 'user', 'content': f'Background {index}: ' + 'x' * 16384},
        {'role': 'assistant', 'content': f'Uncaptured context {index}: ' + 'y' * 16384})]
    current = 'Read the synthetic value without discarding earlier context.'
    messages.append({'role': 'user', 'content': current})
    assert len(encoded(messages)) > 1024 * 1024
    before = len(decisions())
    upstream.function_tools = True
    first = send(product, messages, 'hermes-A', session=session, hermes=True)
    page = catalog(product, first)
    assert page['input_selection']['evidence'] == 'wire_observed', page
    assert page['input_selection']['source_unverified'], page
    users = [c for c in page['contents'] if c['direction'] == 'request_input'
             and c['role'] == 'user' and c['kind'] == 'text']
    source = users[-1]
    body = indexed_content(product, first, source['content_id'])
    assert body['state'] == 'available', body
    assert ''.join(chunk['text'] for chunk in body['chunks']) == current, body
    messages += [
        {'type': 'function_call', 'call_id': 'native-proxy-call', 'name': 'native_probe',
         'arguments': '{}'},
        {'type': 'function_call_output', 'call_id': 'native-proxy-call', 'output': '42'}]
    upstream.function_tools = False
    continued = send(product, messages, 'hermes-A', session=session, hermes=True)
    assert len(decisions()) == before + 1, 'long tool continuation was reclassified'
    wait_for(lambda: complete_content(product, continued), 'long continuation capture incomplete')
    expected = {'source_request_id': first,
                'message_occurrence_id': source['message_occurrence_id']}
    page = catalog(product, continued)
    assert not page['roots_partial'] and page['input_anchor'] == expected, page
    messages += [{'role': 'assistant', 'content': 'native product answer'},
                 {'role': 'user', 'content': current}]
    following = send(product, messages, 'hermes-B', session=session, hermes=True)
    wait_for(lambda: complete_content(product, following), 'long next input capture incomplete')
    assert len(decisions()) == before + 2
    assert catalog(product, following)['input_anchor'] != expected
    product.stop()
    product.start()
    assert catalog(product, continued)['input_anchor'] == expected
    return {'long_hermes_requests': 3, 'long_hermes_source_reopened': True}


def run(repository):
    product, upstream = Product(repository), NativeUpstream()
    product.enable_debug_diagnostics()
    try:
        product.install_codex_fixture(MODEL, 'medium', upstream.base_url, NATIVE_TOKEN)
        product.start()
        saved = save_native_source(product, upstream, NATIVE_TOKEN)
        _, product.model_alias = publish_plan(product, saved['binding_id'], 'responses')
        configure_model_settings_v2(product, [product.plan_id], 'native-content-retry-configure')
        with native_history_decisions(product, product.plan_id, product.editor) as decisions:
            messages = [{'role': 'user', 'content': 'Retain this native input exactly once.'}]
            # A failed response before accepted output proves no provider affinity.
            # Use a non-cooling rejection so this case tests history, not backoff.
            upstream.rejected_status = 400
            first = send(product, messages, 'turn-A', failed=True)
            original = catalog(product, first)
            users = [c for c in original['contents'] if c['role'] == 'user']
            assert len(users) == 1 and users[0]['state'] == 'complete', original
            upstream.rejected_status = None
            retry = send(product, messages, 'turn-A')
            wait_for(lambda: complete_content(product, retry), 'retry capture did not complete')
            assert len(decisions()) == 1, 'same native retry was unnecessarily reclassified'
            retried = catalog(product, retry)
            assert not retried['roots_partial'], retried
            assert retried['input_anchor'] == {
                'source_request_id': first,
                'message_occurrence_id': users[0]['message_occurrence_id']}, retried
            assert not [c for c in retried['contents'] if c['direction'] == 'request_input'], retried
            outputs = [c for c in retried['contents'] if c['direction'] == 'response_delivered']
            assert outputs and all(c['attempt_id'] and c['state'] == 'complete' for c in outputs)
            messages += [{'role': 'assistant', 'content': 'native product answer'},
                         {'role': 'user', 'content': 'Assess the actual preceding execution.'}]
            following = send(product, messages, 'turn-B')
            wait_for(lambda: complete_content(product, following), 'next native capture incomplete')
            assert len(decisions()) == 2, 'the next native activation did not classify'
            assessed = json.dumps(decisions()[-1])
            assert 'Retain this native input exactly once.' in assessed
            assert 'native product answer' in assessed
            assert not content_nacks(product), content_nacks(product)
            assert not durable_gaps(product), durable_gaps(product)
            product.stop()
            product.start()
            reopened = catalog(product, retry)
            assert reopened == retried, 'native retry history changed after reopen'
            body = indexed_content(product, first, users[0]['content_id'])
            assert body['state'] == 'available' and body['next_cursor'] is None, body
            assert ''.join(c['text'] for c in body['chunks']) == messages[0]['content'], body

            carried_source = verify_carried_input_source(product)
            long_hermes = verify_hermes_long_input_source(product, upstream, decisions)

            # Runtime history cannot prove optional body persistence. A failed
            # first capture must remain an explicit gap on a healthy retry.
            product.stop()
            product.env['HIROUTE_TEST_OBSERVATION_CONTENT_SINK'] = 'fail_once'
            product.start()
            upstream.rejected_status = 400
            lost_input = [{'role': 'user', 'content': 'Optional capture was unavailable.'}]
            send(product, lost_input, 'gap-A', failed=True,
                 session='native-content-retry-gap', captured=False)
            wait_for(lambda: content_nacks(product), 'first capture fault was not exercised')
            assert content_nacks(product) == [
                {'channel': 'content', 'reason': 'unavailable', 'retryable': True}]
            upstream.rejected_status = None
            recovered = send(product, lost_input, 'gap-A', session='native-content-retry-gap')
            wait_for(lambda: complete_content(product, recovered), 'healthy retry did not finish')
            for metadata in (False, True):
                page = query(product, 'catalog', {'request_id': recovered, 'limit': 200,
                    'cursor': None, 'include_semantic_metadata': metadata})
                assert page['roots_partial'] and not page.get('input_anchor'), page
                assert [c for c in page['contents'] if c['direction'] == 'response_delivered']
            assert content_nacks(product) == [
                {'channel': 'content', 'reason': 'unavailable', 'retryable': True}]
            print(json.dumps({'scenario': 'native-failed-request-retry-semantic-history',
                'state': 'green', 'real_requests': 5, 'input_occurrences': 1,
                'ordinary_retry_content_nacks': 0, 'ordinary_retry_content_gaps': 0,
                'injected_capture_failures': 1, 'missing_retry_input_explicitly_partial': True,
                'actual_attempts_linked': True, 'history_reopened': True,
                **carried_source, **long_hermes}), flush=True)
    finally:
        try:
            product.close()
        finally:
            upstream.close()


if __name__ == '__main__':
    run(Path(sys.argv[1]))
