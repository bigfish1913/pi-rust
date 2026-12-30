#!/usr/bin/env python3
"""Update at most one reviewed, behind PR. GitHub owns the protected merge."""
import argparse
import json
import os
import re
import subprocess


QUERY = """
query($owner: String!, $name: String!) {
  repository(owner: $owner, name: $name) {
    ref(qualifiedName: "refs/heads/main") { target { oid } }
    pullRequests(first: 100, states: OPEN, baseRefName: "main") {
      pageInfo { hasNextPage }
      nodes {
        number headRefName headRefOid isDraft isCrossRepository maintainerCanModify
        author { login }
        autoMergeRequest { enabledAt mergeMethod enabledBy { login } }
        mergeable mergeStateStatus reviewDecision
        latestOpinionatedReviews(first: 50) {
          pageInfo { hasNextPage }
          nodes { state author { login } commit { oid } }
        }
        commits(last: 1) { nodes { commit { oid statusCheckRollup { state } } } }
      }
    }
  }
}
"""


def gh(*args, token=None):
    env = os.environ.copy()
    env.pop("SYNC_TOKEN", None)
    if token:
        env["GH_TOKEN"] = token
    return json.loads(subprocess.check_output(["gh", "api", *args], env=env, timeout=45))


def snapshot(repo):
    owner, name = repo.split("/")
    data = gh("graphql", "-f", f"query={QUERY}", "-f", f"owner={owner}", "-f", f"name={name}")
    if data.get("errors"):
        raise RuntimeError("Incomplete queue query")
    result = data["data"]["repository"]
    prs = result["pullRequests"]
    if prs["pageInfo"]["hasNextPage"]:
        raise RuntimeError("Too many open PRs for a complete queue snapshot")
    return result["ref"]["target"]["oid"], prs["nodes"]


def opted_in(pr, owner):
    request = pr["autoMergeRequest"]
    return bool(request and request["mergeMethod"] == "SQUASH"
                and (request["enabledBy"] or {}).get("login") == owner
                and not pr["isDraft"] and pr["headRefName"] not in ("main", "preview", "automation/readme-images")
                and not pr["headRefName"].startswith("release-plz-"))


def held(pr):
    reviews = pr["latestOpinionatedReviews"]
    return (pr["mergeable"] == "CONFLICTING" or pr["mergeStateStatus"] == "DIRTY"
            or pr["reviewDecision"] in ("CHANGES_REQUESTED", "REVIEW_REQUIRED")
            or reviews["pageInfo"]["hasNextPage"]
            or any(r["state"] == "CHANGES_REQUESTED" for r in reviews["nodes"]))


def eligible(pr, owner):
    if not opted_in(pr, owner) or held(pr):
        return False
    if pr["isCrossRepository"] and not pr["maintainerCanModify"]:
        return False
    reviews = pr["latestOpinionatedReviews"]
    # The owner cannot approve their own PR. For other contributors, require
    # an owner review on this exact head, including after a contributor push.
    return ((pr["author"] or {}).get("login") == owner or any(
        r["state"] == "APPROVED" and (r["author"] or {}).get("login") == owner
        and (r["commit"] or {}).get("oid") == pr["headRefOid"] for r in reviews["nodes"]))


def select(repo, base, prs):
    owner = repo.split("/")[0]
    ordered = sorted((pr for pr in prs if opted_in(pr, owner)),
                     key=lambda pr: (pr["autoMergeRequest"]["enabledAt"], pr["number"]))
    candidate = None
    for pr in ordered:
        number, head = pr["number"], pr["headRefOid"]
        if not re.fullmatch(r"[0-9a-f]{40}", head) or not re.fullmatch(r"[0-9a-f]{40}", base):
            raise ValueError("Invalid commit identity")
        if held(pr):
            print(f"#{number} needs review or conflict resolution")
            continue
        # Immediately after a push GitHub may still report UNKNOWN. Compare
        # immutable SHAs rather than treating a cached merge status as current.
        relation = gh(f"repos/{repo}/compare/{base}...{head}?per_page=1")["status"]
        if relation == "ahead":
            tip, = pr["commits"]["nodes"]
            if tip["commit"]["oid"] != head:
                raise RuntimeError("PR head changed during selection")
            state = (tip["commit"]["statusCheckRollup"] or {}).get("state")
            if state not in ("FAILURE", "ERROR"):
                print(f"#{number} is current and awaiting protected checks or merge")
                return None
        elif relation == "diverged" and candidate is None:
            if eligible(pr, owner):
                candidate = number, head, pr["autoMergeRequest"]["enabledAt"]
            else:
                print(f"#{number} needs approval on this SHA or maintainer edit access")
        elif relation not in ("diverged", "identical", "behind"):
            raise RuntimeError("Unknown commit relationship")
    return candidate


def run(repo, apply=False, busy=False):
    base, prs = snapshot(repo)
    if busy:
        return any(opted_in(pr, repo.split("/")[0]) and not held(pr) for pr in prs)
    candidate = select(repo, base, prs)
    if not candidate:
        return
    number, head, _ = candidate
    print(f"Selected #{number} at {head} for main {base}")
    if not apply:
        return
    token = os.environ.get("SYNC_TOKEN")
    if not token:
        raise RuntimeError("Missing PR sync credential")
    latest, current = snapshot(repo)
    if latest != base or select(repo, latest, current) != candidate:
        raise RuntimeError("Queue changed before update; no write attempted")
    gh("--method", "PUT", f"repos/{repo}/pulls/{int(number)}/update-branch",
       "-f", f"expected_head_sha={head}", token=token)
    print(f"Requested update for #{number}. GitHub will enforce required checks.")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--apply", action="store_true")
    mode.add_argument("--busy", action="store_true")
    args = parser.parse_args()
    result = run(os.environ["GITHUB_REPOSITORY"], apply=args.apply, busy=args.busy)
    if args.busy:
        print("busy=" + str(result).lower())
