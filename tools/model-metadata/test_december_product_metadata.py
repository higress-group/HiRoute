"""Check the complete shipped model data, including conditions the meter cannot evaluate."""
from decimal import Decimal
import json
from pathlib import Path
import unittest


BUNDLE = Path(__file__).resolve().parents[2] / 'assets/release-facts/current/bundle'
FLASH = 'deepseek-v4.1-flash-1214'
MILLION = Decimal(1_000_000)


class DecemberMetadataTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        data = json.loads((BUNDLE / 'official-model-data.json').read_text())['data']
        cls.metadata = data['metadata_catalog']
        cls.models = {m['model_key']: m for m in cls.metadata['canonical_models']}
        cls.products = {p['product_key']: p for p in cls.metadata['access_products']}
        cls.prices = {(p['product_key'], p['upstream_model_id']): p for p in data['pricing_facts']}
        cls.bindings = cls.metadata['endpoint_bindings']

    def rows(self, product, model, currency):
        price = self.prices[product, model]
        self.assertEqual((price['currency'], price['unit']), (currency, 'per-1m-tokens'))
        return {s['schedule_key']: s for s in price['schedules']}

    def test_qwen_shared_prefill_is_separate_from_provider_mode_limits(self):
        model = self.models['qwen4-35b-a3b']
        self.assertEqual(model['context_tokens']['value'], 1_000_000)
        self.assertEqual({v['tokens']: v['condition'] for v in model['context_variants']}, {
            983_000: 'thinking input maximum; shared total 1000000; output maximum 256000',
            991_000: 'non-thinking input maximum; shared total 1000000; output maximum 128000',
        })
        bindings = [b for b in self.bindings if b['model_key'] == model['model_key']]
        self.assertEqual(len(bindings), 14)
        for binding in bindings:
            with self.subTest(interfaces=binding['interface_candidates']):
                self.assertEqual(binding['capability_overrides']['context_tokens'], 200_000)
                self.assertEqual(binding['availability']['state'], 'conditional')
                self.assertEqual(binding['protocol_qualification'], 'runtime-required')
                note = binding['availability']['condition']
                self.assertIn('editable 200000-token input fallback', note)
                if any('/openai-responses' in key for key in binding['interface_candidates']):
                    self.assertRegex(note, r'truncate.*80%.*does not support input_video')
                    self.assertIn('PDF and explicit caching require separate passthrough checks', note)

    def test_astra_total_input_includes_cache_and_writes_replace_input(self):
        rows = self.rows('openai-platform-global', 'gpt-6.3-astra', 'USD')
        self.assertEqual(len(rows), 18)
        for total, band, threshold, expected in [
            (272000, 'short', 'maximum_input_tokens', '2.239600'),
            (272001, 'long', 'minimum_input_tokens', '4.459216'),
        ]:
            for tier, factor in [('standard', 1), ('fast', 2), ('batch', Decimal('.5'))]:
                key = f'{tier}-{band}-context'
                writes = [rows[f'{key}-cache-write-{ttl}s'] for ttl in (1800, 43200)]
                for row in [rows[key], *writes]:
                    condition = row['condition']
                    self.assertEqual(condition['service_tier'], tier)
                    self.assertEqual(condition['input_basis'], 'total-including-cache-reads-and-writes')
                    self.assertEqual(condition[threshold], total)
                    self.assertEqual(row['application'], 'whole-request')
                for ttl, row in zip((1800, 43200), writes):
                    self.assertEqual(row['condition']['cache_ttl_seconds'], ttl)
                    self.assertEqual(row['condition']['write_billing'], 'replaces-ordinary-input')
                    self.assertEqual(row['condition']['protocol'], 'openai-responses')
                rates = rows[key]['rates']
                # Independent synthetic usage partition. This is not a runtime quote.
                amount = ((total - 4000 - 3000 - 4000) * Decimal(rates['input'])
                          + 4000 * Decimal(rates['cache-read']) + 1000 * Decimal(rates['output'])
                          + 3000 * Decimal(writes[0]['rates']['cache-write'])
                          + 4000 * Decimal(writes[1]['rates']['cache-write']))
                self.assertEqual(amount / MILLION, Decimal(expected) * factor)
        self.assertEqual({b['product_key'] for b in self.bindings if b['model_key'] == 'gpt-6.3-astra'},
                         {'openai-platform-global'})

    def test_bailian_completion_band_and_cache_cost_components(self):
        products = {p for p, model in self.prices if model == FLASH}
        singapore = 'bailian-payg-ap-southeast-1-international'
        self.assertEqual(products, {'bailian-payg-cn', singapore, 'bailian-payg-us-east-1-global',
                                    'bailian-payg-eu-central-1-global', 'bailian-payg-cn-hongkong-global',
                                    'bailian-payg-ap-northeast-1-global'})
        for product in products:
            rows = self.rows(product, FLASH, 'CNY')
            self.assertEqual(set(rows), {'peak', 'off-peak'})
            peak = rows['peak']['condition']
            self.assertEqual(peak['days'], ['monday', 'tuesday', 'wednesday', 'thursday', 'friday'])
            self.assertEqual(peak['windows'], [{'start': '09:00', 'end': '12:00'}, {'start': '14:00', 'end': '18:00'}])
            self.assertEqual(rows['off-peak']['condition']['complement_of'], 'peak')
            for band, expected in [('peak', '.1347608'), ('off-peak', '.0673804')]:
                condition = rows[band]['condition']
                self.assertEqual(condition['billing_clock'], 'response-completion')
                self.assertEqual(condition['timezone'], 'Asia/Shanghai')
                self.assertEqual(condition['holiday_calendar'], 'Chinese public holidays')
                self.assertEqual(condition['holiday_override'], 'off-peak-all-day')
                self.assertEqual(condition['weekends'], 'off-peak-all-day-including-makeup-workdays')
                self.assertEqual(condition['implicit_cache_write'], 'no-surcharge')
                rates = {key: Decimal(rate) for key, rate in rows[band]['rates'].items()}
                self.assertEqual(rates['cache-read'], rates['input'] * Decimal('.02'))
                if product == singapore:
                    self.assertEqual(condition['deployment_scope'], 'International')
                    cost = ((100000 - 80000) * rates['input'] + 80000 * rates['cache-read'] + 10000 * rates['output'])
                    self.assertEqual(cost / MILLION, Decimal(expected))
                else:
                    self.assertEqual(rates['input'], 2 if band == 'peak' else 1)
                    self.assertEqual(rates['output'], 8 if band == 'peak' else 4)

    def test_other_hosts_have_independent_clocks_and_ids(self):
        direct = self.rows('deepseek-platform', 'deepseek-flash', 'USD')
        self.assertEqual(direct['peak']['condition']['timezone'], 'UTC')
        self.assertEqual(direct['peak']['condition']['windows'],
                         [{'start': '01:00', 'end': '04:00'}, {'start': '06:00', 'end': '10:00'}])
        self.assertNotEqual(direct['peak']['condition']['billing_clock'], 'response-completion')
        self.assertEqual(self.models['deepseek-v4-1-flash-1017']['upstream_ids'], ['deepseek-v4.1-flash-1017'])
        for suffix, off, peak in [('', ('1', '4', '0.02'), ('2', '8', '0.04')),
                                  ('-economy', ('0.8', '3.2', '0.016'), ('1.6', '6.4', '0.032'))]:
            rows = self.rows('volcengine-ark-payg-cn', f'deepseek-v4-1-flash{suffix}-261214', 'CNY')
            for band, values in [('off-peak', off), ('peak', peak)]:
                self.assertEqual(rows[band]['condition']['billing_clock'], 'unconfirmed')
                self.assertEqual(rows[band]['rates'], dict(zip(('input', 'output', 'cache-read'), values)))
        self.assertEqual(self.products['volcengine-coding-plan-cn']['disposition'], ['excluded-first-release'])

    def test_gemini_tiers_locations_and_pending_cache_writes(self):
        for key, locations, writes, levels in [
            ('gemini-helium', ['global', 'us'], ['1.875', '2.0625'], ['minimal', 'low', 'medium', 'high', 'xhigh']),
            ('gemini-4-neon', ['global', 'us', 'eu'], ['3.75', '4.125', '4.125'], ['low', 'medium', 'high', 'xhigh']),
        ]:
            model = self.models[key]
            self.assertEqual(model['context_tokens']['value'], 1048576)
            self.assertEqual(model['max_output_tokens']['state'], 'shared_total_budget')
            self.assertEqual(model['reasoning']['profiles'], levels)
            self.assertEqual(model['reasoning']['default'], 'high')
            cloud = self.rows('vertex-gemini', key, 'USD')
            dev = self.rows('gemini-api', key, 'USD')
            self.assertEqual({s['condition']['tier'] for s in dev.values()}, {'standard', 'priority', 'flex', 'batch'})
            self.assertEqual({s['condition']['region'] for s in cloud.values()}, set(locations))
            self.assertEqual({s['condition']['service_tier'] for s in cloud.values()}, {'standard', 'priority', 'batch'})
            for row in cloud.values():
                self.assertEqual(row['condition']['entitlement'], 'verified-enterprise-customer')
            global_rates, regional_rates = {
                'gemini-helium': (('1.50', '7.50', '0.075'), ('1.65', '8.25', '0.0825')),
                'gemini-4-neon': (('3', '15', '0.15'), ('3.30', '16.50', '0.165')),
            }[key]
            components = ('input', 'output', 'cache-read')
            self.assertEqual(dev['standard']['rates'], dict(zip(components, global_rates)))
            for region, rate in zip(locations, writes):
                expected = global_rates if region == 'global' else regional_rates
                self.assertEqual(cloud[f'standard-{region}']['rates'], dict(zip(components, expected)))
                self.assertEqual(cloud[f'standard-{region}-cache-write-from-20270112']['rates'], {'cache-write': rate})
            for table, count in [(dev, 3), (cloud, len(locations) * 3)]:
                future = [s for s in table.values() if 'cache-write' in s['rates']]
                self.assertEqual(len(future), count)
                for row in future:
                    self.assertEqual(row['condition']['effective_from'], '2027-01-12')
                    self.assertNotEqual(row['condition'].get('tier'), 'batch')

    def test_regional_prices_and_cache_lifetimes_do_not_cross_products(self):
        for product, model, currency, amounts in [
            ('anthropic-platform', 'claude-opus-5-6', 'USD', ('4', '20', '0.20', '5', '8')),
            ('anthropic-platform', 'claude-sonnet-5-6', 'USD', ('2', '10', '0.10', '2.5', '4')),
            ('bailian-payg-cn', 'qwen4-35b-a3b', 'CNY', ('0.4', '2.4', '0.02', '0.5', '0.8')),
            ('bailian-payg-ap-southeast-1-international', 'qwen4-35b-a3b', 'CNY',
             ('0.438', '2.625', '0.022', '0.547', '0.875')),
            ('minimax-payg-global', 'MiniMax-M4', 'USD', ('0.80', '3.10', '0.05')),
            ('minimax-payg-global', 'MiniMax-M4-Highspeed', 'USD', ('1.60', '6.20', '0.10')),
            ('minimax-payg-us-partners', 'MiniMax-M4', 'USD', ('1.20', '4.65', '0.075')),
            ('minimax-payg-us-partners', 'MiniMax-M4-Highspeed', 'USD', ('2.40', '9.30', '0.15')),
            ('bailian-payg-cn', 'MiniMax/MiniMax-M4', 'CNY', ('5', '20')),
            ('zai-general-global', 'glm-5.4', 'USD', ('1.40', '4.40', '0.26')),
            ('bailian-payg-cn', 'glm-5.4', 'CNY', ('8', '28')),
            ('bailian-payg-cn', 'ZHIPU/GLM-5.4', 'CNY', ('8', '28')),
            ('bailian-payg-ap-southeast-1-international', 'glm-5.4', 'CNY', ('10.208', '32.084')),
        ]:
            with self.subTest(product=product, model=model):
                rows = self.rows(product, model, currency)
                self.assertEqual(rows.pop('standard')['rates'], dict(zip(('input', 'output', 'cache-read'), amounts)))
                expected = dict(zip((300, 3600), amounts[3:]))
                self.assertEqual({s['condition']['cache_ttl_seconds']: s['rates']['cache-write']
                                  for s in rows.values()}, expected)
        for product in ['zhipu-general-cn', 'zhipu-coding-cn', 'zai-devpack-global']:
            self.assertNotIn((product, 'glm-5.4'), self.prices)

    def test_direct_deprecations_do_not_retire_hosted_models(self):
        for product in ['kimi-platform-cn', 'kimi-platform-global']:
            direct = [b for b in self.bindings if b['product_key'] == product and b.get('lifecycle') == 'deprecated'
                      and b['model_key'] in ('kimi-k2-6', 'kimi-k2-7-code')]
            self.assertEqual({b['upstream_model_id'] for b in direct},
                             {'kimi-k2.6', 'kimi-k2.7-code', 'kimi-k2.7-code-highspeed'})
            for binding in direct:
                self.assertEqual(binding['availability']['state'], 'conditional')
                self.assertIn('before 2026-11-01', binding['availability']['condition'])
                self.assertIn('exact date unknown', binding['availability']['condition'])
        hosted = [b for b in self.bindings if b['product_key'] in ('bailian-payg-cn', 'kimi-code-subscription')
                  and b['model_key'] in ('kimi-k2-6', 'kimi-k2-7-code')]
        self.assertEqual({b['upstream_model_id'] for b in hosted},
                         {'kimi-k2.6', 'kimi-k2.7-code', 'kimi-for-coding-highspeed'})
        for binding in hosted:
            self.assertNotIn(binding.get('lifecycle'), ('deprecated', 'retired'))
        argon, = [b for b in self.bindings if b['product_key'] == 'gemini-api' and b['model_key'] == 'gemini-4-argon']
        self.assertEqual(argon['lifecycle'], 'deprecated')
        self.assertIn('gemini-4-carbon', argon['availability']['condition'])
        prices = self.rows('gemini-api', 'gemini-4-argon', 'USD')
        self.assertEqual(max(s['condition']['end_date_inclusive'] for s in prices.values()), '2026-12-14')

    def test_subscription_and_decision_history_are_separate(self):
        for tier in ['personal', 'team']:
            plan = f'bailian-token-{tier}-cn-beijing'
            self.assertFalse(any(product == plan for product, _ in self.prices))
            self.assertIn('half-Credits', self.products[plan]['restriction'])
            binding, = [b for b in self.bindings if b['product_key'] == plan and b['model_key'] == 'decision-model']
            self.assertEqual(binding['interface_candidates'], [plan + '/system-one'])
            self.assertFalse(binding.get('decision_constraints'))
            self.assertIn('Credits', binding['availability']['condition'])
        preview = [b for b in self.bindings if b['model_key'] == 'decision-model-preview']
        self.assertEqual(len(preview), 2)
        for binding in preview:
            self.assertEqual((binding['lifecycle'], binding['availability']['state']), ('retired', 'unavailable'))
            self.assertIn('2026-12-14', binding['availability']['condition'])
            self.assertEqual(binding['decision_constraints'][0]['request_tokens'], 65536)
        self.assertEqual(self.products['minimax-m-plan-global']['documented_upstream_model_ids'], ['MiniMax-M4'])
        self.assertFalse(any(product == 'minimax-m-plan-global' for product, _ in self.prices))
