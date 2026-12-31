import copy
import json
import os
import tempfile
import unittest
from pathlib import Path
from unittest import mock

import autofix

ISSUE = {
    "number": 7, "title": "HUD is blurry", "body": "", "state": "OPEN", "createdAt": "2026-01-02",
    "repository": {"name": "VanillaHUD", "defaultBranchRef": {"name": "main"}},
    "author": {"login": autofix.BOT, "__typename": "Bot"},
    "labels": {"nodes": [{"name": "bug"}, {"name": "support"}]},
    "assignees": {"totalCount": 0}, "comments": {"nodes": []}, "timelineItems": {"nodes": []},
}


def issue(*extra_labels, **changes):
    i = {**copy.deepcopy(ISSUE), **changes}
    i["labels"]["nodes"] += [{"name": n} for n in extra_labels]
    return i


def patch(name="src/A.java", line="int a;", mode="100644"):
    return (f"diff --git a/{name} b/{name}\nnew file mode {mode}\nindex 0000000..1111111\n--- /dev/null\n+++ b/{name}\n"
            f"@@ -0,0 +1 @@\n+{line}\n")


class Pick(unittest.TestCase):
    def test_takes_a_plain_bug(self):
        self.assertIsNone(autofix.refusal(issue()))

    def test_refuses(self):
        pr = {"nodes": [{"source": {"state": "OPEN", "url": "u"}}]}
        for bad in (issue("Enhancement"), issue("reviewing"), issue("autofix-skipped"), issue(state="CLOSED"),
                    issue(author={"login": autofix.BOT, "__typename": "User"}), issue(author=None),
                    issue(assignees={"totalCount": 1}), issue(timelineItems=pr),
                    issue(labels={"nodes": [{"name": "support"}]}),
                    issue(repository={"name": "plus-backend"})):
            self.assertIsNotNone(autofix.refusal(bad), bad)

    def test_a_person_can_retry_but_not_a_feature(self):
        self.assertIsNone(autofix.refusal(issue("autofix-skipped"), retry=True))
        self.assertIsNotNone(autofix.refusal(issue("feature"), retry=True))

    def test_closed_pull_request_does_not_block(self):
        self.assertIsNone(autofix.refusal(issue(timelineItems={"nodes": [{"source": {"state": "CLOSED", "url": "u"}}, {}]})))

    def test_crash_first_then_oldest_and_full_repos_wait(self):
        old, crash = issue(createdAt="2026-01-01"), issue(title="Crash on join", number=8)
        self.assertEqual(autofix.choose([old, issue(), crash], {})["number"], 8)
        self.assertEqual(autofix.choose([issue(), old], {})["createdAt"], "2026-01-01")
        self.assertIsNone(autofix.choose([crash], {"VanillaHUD": autofix.MAX_OPEN_PRS}))


class Patch(unittest.TestCase):
    def test_accepts_code_and_english(self):
        self.assertIsNone(autofix.bad_patch(patch()))
        self.assertIsNone(autofix.bad_patch(patch("src/assets/x/lang/en_us.json")))

    def test_refuses(self):
        for bad in ("", patch(".github/workflows/a.yml"), patch("gradlew"), patch("build.gradle.kts"),
                    patch("buildSrc/A.kt"), patch("scripts/check.txt"), patch("a/b.py"), patch("gradle.properties"), patch("gradle/libs.versions.toml"), patch(".gitattributes"),
                    patch("src/assets/x/lang/de_de.json"), patch(mode="120000"),
                    patch(line="ghp_" + "a" * 36),
                    patch(line="x\n".join("+" for _ in range(1))) + "".join(patch(f"src/{n}.java") for n in range(30))):
            self.assertIsNotNone(autofix.bad_patch(bad), bad[:80])

    def test_refuses_moving_a_protected_file(self):
        move = "diff --git a/gradlew b/src/x\nsimilarity index 100%\nrename from gradlew\nrename to src/x\n"
        self.assertIn("gradlew", autofix.bad_patch(move))

    def test_refuses_the_key(self):
        with mock.patch.dict(os.environ, AUTOFIX_CPA_KEY="plainkey"):
            self.assertIsNotNone(autofix.bad_patch(patch(line="plainkey")))


class Text(unittest.TestCase):
    def test_public_text(self):
        got = autofix.clean_text("Hi @someone, fixes #3 <!-- x -->see https://evil.example/a and https://github.com/a/b `@Inject`")
        self.assertEqual(got, "Hi someone, see #3 see  and https://github.com/a/b `@Inject`")

    def test_history_keeps_only_the_teams_words(self):
        def said(who, body):
            return {"authorAssociation": who, "body": body}
        notes = autofix.closed_notes({"number": 3, "title": "Cap HUDs", **said("NONE", "stranger"), "reviews": {"nodes": []},
                                      "comments": {"nodes": [said("MEMBER", "wrong layer"), said("NONE", "spam")]}})
        self.assertEqual(notes, "# #3 Cap HUDs\n\nwrong layer\n")

    def test_only_judging_steps_read_the_players_words(self):
        with tempfile.TemporaryDirectory() as d, mock.patch.dict(os.environ, AUTOFIX_MODEL="f", AUTOFIX_REVIEW_MODEL="r"):
            fixer = autofix.Fixer({"repo": "VanillaHUD", "title": "add a setting", "body": "", "notes": []}, Path(d))
        self.assertIn("add a setting", fixer.about(False))
        fixer.diagnosis = {"cause": "c"}
        self.assertNotIn("add a setting", fixer.about(False))
        self.assertIn("add a setting", fixer.about(True))

    def test_node(self):
        nodes = [":minecraft:1.8.9-ornithe", ":minecraft:1.21.1-fabric", ":minecraft:1.21.11-fabric", ":minecraft:26.2-fabric"]
        self.assertEqual(autofix.node_for(nodes, "Minecraft 1.21.11, Fabric 0.20.1"), ":minecraft:1.21.11-fabric")
        self.assertEqual(autofix.node_for(nodes, "no version"), ":minecraft:26.2-fabric")


class Loop(unittest.TestCase):
    """The order of the steps, with the models and builds replaced."""

    def go(self, answers, builds=()):
        builds, asked = list(builds), []
        with tempfile.TemporaryDirectory() as d, mock.patch.dict(os.environ, AUTOFIX_MODEL="f", AUTOFIX_REVIEW_MODEL="r"):
            fixer = autofix.Fixer({"repo": "VanillaHUD", "title": "", "body": "", "notes": []}, Path(d))
            state = {"patch": ""}

            def ask(step, model, shape, prompt, write=False, whole_issue=False):
                asked.append(step)
                answer = answers.pop(0)
                if write and "edit" in answer:
                    state["patch"] = patch(line=answer.pop("edit"))
                return answer

            fixer.ask, fixer.diff, fixer.context = ask, lambda: state["patch"], lambda: ""
            fixer.checkout = fixer.unpack_sources = lambda: None
            fixer.gradle_run = lambda *a, **k: (builds.pop(0) if builds else True, "log")
            try:
                return fixer.fix(), asked
            except autofix.Stop as why:
                return str(why), asked

    diagnosis = {"verdict": "fix", "reason": "", "cause": "c", "proof": "p", "plan": ""}
    ok = {"passed": True, "rules": []}
    no = {"passed": False, "rules": [{"rule": "hides the symptom", "verdict": "reject", "reason": "cap"}]}
    none = {"findings": []}

    def text(self, edit):
        return {"done": True, "problem": "", "title": "fix: a", "body": "b", "edit": edit}

    def judged(self, **edit):
        return {"decisions": [], "title": "fix: a", "body": "b", **edit}

    def test_clean_run(self):
        got, asked = self.go([self.diagnosis, self.text("a"), self.ok, self.none])
        self.assertEqual(got["title"], "fix: a")
        self.assertEqual(asked, ["Diagnosis", "Write the fix", "Approach gate", "Review 1"])

    def test_feature_request_never_gets_edited(self):
        got, asked = self.go([{**self.diagnosis, "verdict": "not_a_bug", "reason": "wants a new HUD"}])
        self.assertIn("wants a new HUD", got)
        self.assertEqual(asked, ["Diagnosis"])

    def test_two_rejects_stop(self):
        got, _ = self.go([self.diagnosis, self.text("a"), self.no, self.text("b"), self.no])
        self.assertIn("rejected twice", got)

    def test_a_reject_wins_over_passed(self):
        got, _ = self.go([self.diagnosis, self.text("a"), {**self.no, "passed": True}, self.text("b"), self.no])
        self.assertIn("rejected twice", got)

    def test_build_that_never_passes_stops(self):
        got, _ = self.go([self.diagnosis, self.text("a"), self.text("b"), self.text("c")], [False] * 3)
        self.assertIn("does not compile", got)

    def test_lint_is_fixed_and_leftovers_do_not_stop_the_fix(self):
        got, asked = self.go([self.diagnosis, self.text("a"), self.text("b"), self.ok, self.none], [True, False, True])
        self.assertIn("+b", got["patch"])
        self.assertIn("Fix the lint", asked)
        got, _ = self.go([self.diagnosis, self.text("a"), self.text("a"), self.ok, self.none], [True, False])
        self.assertIn("+a", got["patch"])

    def test_lint_edit_that_breaks_the_build_stops(self):
        got, _ = self.go([self.diagnosis, self.text("a"), self.text("b"), self.text("c")], [True, False, False, False])
        self.assertIn("final fix does not compile", got)

    def test_review_edit_is_reviewed_built_and_gated_again(self):
        finding = {"findings": [{"severity": "must", "place": "a", "case": "b", "smallest_fix": "c"}]}
        got, asked = self.go([self.diagnosis, self.text("a"), self.ok, finding, self.judged(edit="b"), self.none, self.ok])
        self.assertIn("+b", got["patch"])
        self.assertEqual(asked[-3:], ["Answer review 1", "Review 2", "Approach gate"])

    def test_review_that_never_settles_stops(self):
        finding = {"findings": [{"severity": "must", "place": "a", "case": "b", "smallest_fix": "c"}]}
        rounds = [x for n in "bcd" for x in (finding, self.judged(edit=n))]
        got, _ = self.go([self.diagnosis, self.text("a"), self.ok, *rounds])
        self.assertIn("still found problems", got)


class Publish(unittest.TestCase):
    def go(self, result):
        calls = []

        def gh(*args, **kw):
            calls.append(args)
            return json.dumps({"data": {"repository": {"issue": issue()}}}) if args[0] == "api" else ""

        here = os.getcwd()
        with tempfile.TemporaryDirectory() as d, mock.patch.object(autofix, "gh", gh), \
                mock.patch.dict(os.environ, REPO="VanillaHUD", ISSUE="7"):
            os.chdir(d)
            try:
                if result:
                    Path("issue.json").write_text(json.dumps({"branch": "main"}))
                    Path("result.json").write_text(json.dumps(result))
                autofix.publish()
            finally:
                os.chdir(here)
        return calls

    def test_failed_or_stopped_runs_release_the_issue(self):
        good = {"title": "fix: a", "body": "b", "patch": patch()}
        for result in (None, {"stopped": "unproven"}, good, {**good, "patch": patch("gradlew")}, {**good, "body": "by Claude"},
                       {**good, "title": "<!-- x -->"}):
            calls = self.go(result)
            self.assertIn(("issue", "edit", 7, "-R", "Polyfrost/VanillaHUD", "--remove-label", "reviewing"), calls)
            self.assertFalse([c for c in calls if c[0] == "pr"])


if __name__ == "__main__":
    unittest.main()
