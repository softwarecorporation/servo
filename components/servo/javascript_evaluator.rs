/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use embedder_traits::{JSValue, JavaScriptEvaluationError, JavaScriptEvaluationId};
use rustc_hash::FxHashMap;
use servo_base::id::WebViewId;
use servo_constellation_traits::EmbedderToConstellationMessage;

use crate::proxies::ConstellationProxy;

struct PendingEvaluation {
    callback: Box<dyn FnOnce(Result<JSValue, JavaScriptEvaluationError>)>,
}

pub(crate) struct JavaScriptEvaluator {
    current_id: JavaScriptEvaluationId,
    constellation_proxy: ConstellationProxy,
    pending_evaluations: FxHashMap<JavaScriptEvaluationId, PendingEvaluation>,
}

impl JavaScriptEvaluator {
    pub(crate) fn new(constellation_proxy: ConstellationProxy) -> Self {
        Self {
            current_id: JavaScriptEvaluationId(0),
            constellation_proxy,
            pending_evaluations: Default::default(),
        }
    }

    fn generate_id(&mut self) -> JavaScriptEvaluationId {
        let next_id = JavaScriptEvaluationId(self.current_id.0 + 1);
        std::mem::replace(&mut self.current_id, next_id)
    }

    pub(crate) fn evaluate(
        &mut self,
        webview_id: WebViewId,
        script: String,
        callback: Box<dyn FnOnce(Result<JSValue, JavaScriptEvaluationError>)>,
    ) {
        self.send(webview_id, script, false, callback);
    }

    /// Evaluates `script` in the world of the host of the page, where the page
    /// cannot see what the script stores.
    pub(crate) fn evaluate_in_host_world(
        &mut self,
        webview_id: WebViewId,
        script: String,
        callback: Box<dyn FnOnce(Result<JSValue, JavaScriptEvaluationError>)>,
    ) {
        self.send(webview_id, script, true, callback);
    }

    fn send(
        &mut self,
        webview_id: WebViewId,
        script: String,
        host_world: bool,
        callback: Box<dyn FnOnce(Result<JSValue, JavaScriptEvaluationError>)>,
    ) {
        // Every script runs in the page. One answered elsewhere, such as in an
        // isolate of the embedder's own, tells the embedder about no page.
        let evaluation_id = self.generate_id();
        let message = if host_world {
            EmbedderToConstellationMessage::EvaluateJavaScriptInHostWorld(
                webview_id,
                evaluation_id,
                script,
            )
        } else {
            EmbedderToConstellationMessage::EvaluateJavaScript(webview_id, evaluation_id, script)
        };
        self.constellation_proxy.send(message);
        self.pending_evaluations
            .insert(evaluation_id, PendingEvaluation { callback });
    }

    pub(crate) fn finish_evaluation(
        &mut self,
        evaluation_id: JavaScriptEvaluationId,
        result: Result<JSValue, JavaScriptEvaluationError>,
    ) {
        (self
            .pending_evaluations
            .remove(&evaluation_id)
            .expect("Received request to finish unknown JavaScript evaluation.")
            .callback)(result)
    }
}

#[cfg(test)]
mod tests {
    use embedder_traits::JSValue;
    use servo_base::id::{BrowsingContextId, WebViewId};
    use servo_constellation_traits::EmbedderToConstellationMessage;
    use crossbeam_channel::TryRecvError;

    use super::JavaScriptEvaluator;
    use crate::proxies::ConstellationProxy;

    fn test_webview_id(index: u32) -> WebViewId {
        let browsing_context_id =
            BrowsingContextId::from_string(&format!("BrowsingContext(1234,{index})"))
                .expect("test browsing context id should parse");
        WebViewId::mock_for_testing(browsing_context_id)
    }

    #[test]
    fn every_script_runs_in_the_page() {
        let (proxy, receiver) = ConstellationProxy::new();
        let mut evaluator = JavaScriptEvaluator::new(proxy);
        let scripts = [
            "1 + 1",
            "typeof window",
            "location.href",
            "document.title = 'Title'",
            "window.__soliloquyEval('webview.describe')",
        ];
        for (index, script) in scripts.iter().enumerate() {
            let webview_id = test_webview_id(index as u32 + 41);
            evaluator.evaluate(webview_id, script.to_string(), Box::new(|_| {}));

            match receiver.try_recv() {
                Ok(EmbedderToConstellationMessage::EvaluateJavaScript(id, evaluation_id, sent)) => {
                    assert_eq!(id, webview_id);
                    assert_eq!(sent, *script);
                    // The caller waits for the page, which answers by the id it was given.
                    evaluator.finish_evaluation(evaluation_id, Ok(JSValue::Undefined));
                },
                _ => panic!("expected EvaluateJavaScript for {script:?}"),
            }
            assert!(matches!(receiver.try_recv(), Err(TryRecvError::Empty)));
        }
    }
}
