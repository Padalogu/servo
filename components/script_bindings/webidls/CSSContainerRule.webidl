/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

// https://drafts.csswg.org/css-conditional-5/#the-csscontainerrule-interface

dictionary CSSContainerCondition {
  required CSSOMString name;
  required CSSOMString query;
};

[Pref="layout_css_container_queries_enabled", Exposed=Window]
interface CSSContainerRule : CSSConditionRule {
  readonly attribute CSSOMString containerName;
  readonly attribute CSSOMString containerQuery;
  readonly attribute /*FrozenArray<CSSContainerCondition>*/ any conditions;
};
