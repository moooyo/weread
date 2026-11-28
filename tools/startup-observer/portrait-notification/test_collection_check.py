"""Verify isolation, one-shot admission, and the untimed collection handback."""

import argparse
import io
import json
from pathlib import Path
import sys
import unittest
from unittest.mock import patch

HERE = Path(__file__).resolve().parent
sys.path[:0] = [str(HERE), str(HERE.parent)]
import driver_ab as metric
import freeze_first_screen as frozen
import run_collection_check as check
import run_stock_ab_visit as runner
from qualified_submit import qualify
from test_driver_ab import LiveShapeTests as Fixtures


WORK = MATERIAL = None


class CollectionCheckTests(unittest.TestCase):
    def apply(self, scenario):
        Fixtures.apply(self, scenario)

    def as_check(self, case):
        case.config |= check.SLOT | {'purpose':check.PURPOSE}
        case.args.owner = check.OWNER
        self.enterContext(patch.object(check, 'PLAN', case.plan.name))
        self.enterContext(patch.object(check, 'read_plan', return_value=(case.config | {'owner':check.OWNER},
                                                                      case.expected_baseline,case.code)))
        self.enterContext(patch.object(check, 'references', return_value=case.reference))

    def test_exact_purpose_and_success_are_not_a_performance_sample(self):
        def scenario(case):
            self.as_check(case)
            self.assertEqual(case.run_visit(),0)
            operations = json.loads((case.attempt/'operations.json').read_bytes())
            self.assertEqual(operations['primary'],'not_timed')
            self.assertNotIn('qualified', operations)
            with self.assertRaisesRegex(runner.Refused,'diagnostic_only'):
                qualify(operations)
            result = check.result(case.root,case.root)
            self.assertEqual(result['result'],'collected_and_returned')
            self.assertEqual(result['endpoints_present'],list(metric.ENDPOINTS))
            self.assertEqual(result['formal_pairs'],0)
            self.assertFalse(result['startup_timing_eligible']); self.assertFalse(result['optical_completion_measured'])
            self.assertEqual(case.calls[-6:],['portrait_diagnostic','stop','restore','close','absent','audit_after'])
            self.assertEqual(case.calls.count('tap'),1)
            self.assertFalse(case.token.exists()); self.assertFalse(case.stage.exists()); case.assert_lock(held=False)
        self.apply(scenario)

    def test_failed_collection_keeps_its_category_and_the_normal_handback(self):
        def scenario(case):
            self.as_check(case)
            case.fail_anchor = True
            self.assertEqual(case.run_visit(),0)
            result = check.result(case.root,case.root)
            self.assertTrue(result['released']); self.assertEqual(result['result'],'returned_without_collection')
            self.assertEqual(result['read_evidence']['refusal'],'submit_anchor')
            self.assertNotIn('endpoints_present',result)
            self.assertFalse(case.stage.exists()); self.assertFalse(case.token.exists()); case.assert_lock(held=False)
        self.apply(scenario)

    def test_trial_rejects_non_a_and_non_single_visit_with_no_device_action(self):
        def scenario(case):
            self.as_check(case)
            for change in (dict(lane='B'),dict(slot=1),dict(pair=1),dict(slot=False),dict(role='measured')):
                with self.subTest(change=change), patch.object(case,'config',case.config|change):
                    with self.assertRaisesRegex(runner.Refused,'invalid_collection_check_scope'):
                        case.run_visit()
            self.assertFalse(case.attempt.exists()); self.assertEqual(case.lease.requested,0); self.assertEqual(case.calls,[])
        self.apply(scenario)

    def test_exact_returned_original_is_required_before_navigation(self):
        def scenario(case):
            self.as_check(case)
            original = case.expected_baseline
            changed = original['application'].split(':'); changed[1] = str(int(changed[1])+1)
            case.args.expected_installation = original | {'application':':'.join(changed)}
            self.assertEqual(case.run_visit(),1)
            self.assertNotIn('prepare',case.calls); self.assertNotIn('tap',case.calls)
            self.assertFalse(case.stage.exists()); self.assertFalse(case.token.exists()); case.assert_lock(held=False)
        self.apply(scenario)

    def test_recovery_with_original_token_never_relaunches_or_overwrites_read(self):
        def scenario(case):
            self.as_check(case)
            hold = case.root/'incomplete-restore'
            hold.touch()
            self.assertEqual(case.run_visit(),2)
            initial = case.receipt.read_bytes()
            self.assertTrue(case.token.exists()); case.assert_lock(held=False)
            with self.assertRaisesRegex(runner.Refused,'unconfirmed_collection_handback'):
                check.result(case.root,case.root)
            hold.unlink(); case.calls.clear(); case.args.recover = case.attempt
            self.assertEqual(case.run_visit(),0)
            self.assertEqual(case.calls,['stop','restore','close','absent','audit_after'])
            self.assertEqual(case.receipt.read_bytes(),initial)
            self.assertFalse(case.token.exists()); self.assertFalse(case.stage.exists()); case.assert_lock(held=False)
        self.apply(scenario)


class OfflinePlanTests(unittest.TestCase):
    def command(self, action, *options, status):
        argv = ['collection-check',action,'--work',str(WORK),'--material',str(MATERIAL),*options]
        # No mock for the qualified archive or verifier. Any credential,
        # transport, or device lock path is a fixture failure.
        with patch.object(check,'HERE',WORK/'src/tools/startup-observer/portrait-notification'), patch('sys.argv',argv), \
             patch('sys.stdout',io.StringIO()) as stdout, patch.object(runner,'password_input',side_effect=AssertionError), \
             patch.object(runner,'physical_operation',side_effect=AssertionError), patch.object(runner.runpy,'run_path',side_effect=AssertionError):
            self.assertEqual(check.main(),status)
        return json.loads(stdout.getvalue())

    def test_seal_material_is_a_single_untimed_a_and_preflight_never_reads_auth(self):
        meta,_,_ = check.read_plan(WORK,MATERIAL)
        self.assertEqual({key:meta[key] for key in check.SLOT},check.SLOT)
        self.assertEqual(meta['purpose'],check.PURPOSE)
        self.assertFalse(meta['startup_timing_eligible']); self.assertFalse(meta['optical_completion_measured'])
        out = self.command('preflight',status=0)
        self.assertTrue(out['validated']); self.assertFalse(out['device_accessed']); self.assertFalse(out['lease_requested'])
        self.assertFalse((WORK/check.PLAN/'attempt').exists())
        self.assertFalse((WORK/'B.tgz').exists()); self.assertFalse((WORK/'visits').exists())

    def test_prepared_visit_without_distinct_handoff_or_validation_refuses(self):
        unapproved = self.command('visit',status=2)
        self.assertEqual(unapproved['reason'],'explicit_collection_handoff_required')
        self.assertFalse((WORK/check.VALIDATED).exists())
        self.assertEqual(self.command('visit','--handoff-confirmed',status=2)['reason'],
                         'collection_check_offline_validation_required')
        self.assertFalse((WORK/check.PLAN/'attempt').exists())


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('work',type=Path)
    parser.add_argument('material',type=Path)
    args = parser.parse_args()
    WORK, MATERIAL = args.work,args.material
    frozen.isolated()
    suite = unittest.TestSuite()
    loader = unittest.TestLoader()
    for test in (OfflinePlanTests,CollectionCheckTests):
        suite.addTests(loader.loadTestsFromTestCase(test))
    result=unittest.TextTestRunner(verbosity=2).run(suite)
    raise SystemExit(not result.wasSuccessful() or bool(result.skipped))
