//! Fixed DOM operations in Chrome's isolated world. Caller values are JSON data.
use std::path::PathBuf;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::time::{sleep, timeout};

use super::{BrowserError, field, protocol::Session};
use crate::domain::models::ScreenSnapshot;

const OBSERVE: &str = r#"() => {
    if (!document.body || document.readyState === 'loading') return null;
    const visible = el => !el.closest('[aria-hidden=true], [inert]')
        && el.checkVisibility({visibilityProperty:true}) && el.getClientRects().length > 0;
    const shows = query => Array.from(document.querySelectorAll(query)).some(visible);
    const captcha = /verify (that )?you('re| are) (a )?human|i.m not a robot|complete the captcha|two.factor authentication|enter (the |your )?verification code/i;
    let gate = null;
    let prompt = {};
    if (shows('input[type=password],input[autocomplete=one-time-code],iframe[src*="captcha" i],iframe[title*="captcha" i],iframe[src*="challenges.cloudflare.com"]')) {
        gate = 'waiting_for_sign_in';
    } else {
        const dialog = Array.from(document.querySelectorAll(
            'dialog[open],[role=dialog],[role=alertdialog],[data-autodroid-decision]'
        )).find(visible);
        if (dialog) {
            gate = 'waiting_for_decision';
            const question = labelOf(dialog) || dialog.innerText.trim();
            const choices = dialog.querySelectorAll('button,[role=button],input[type=submit],[role=option]');
            const options = Array.from(choices).filter(visible)
                .filter(el => !el.matches(':disabled,[aria-disabled=true]'))
                .map(el => (el.innerText || labelOf(el) || el.value || '').trim()).filter(Boolean);
            prompt = {question:question.slice(0,1024), options};
        }
    }
    function roleOf(el) {
        const roles = {a:'link', button:'button', textarea:'textbox', select:'combobox', img:'img'};
        const inputs = {checkbox:'checkbox', radio:'radio', range:'slider', number:'spinbutton',
            submit:'button', button:'button', reset:'button', file:'button', search:'searchbox'};
        if (el.hasAttribute('role')) return el.getAttribute('role');
        if (el.localName==='input') return inputs[el.type] || 'textbox';
        return roles[el.localName] || el.localName;
    }
    function labelOf(el) {
        const refs = el.getAttribute('aria-labelledby')?.trim().split(/\s+/) || [];
        const labelled = refs.map(id => document.getElementById(id)?.textContent).join(' ').trim();
        return labelled || el.getAttribute('aria-label') || el.labels?.[0]?.innerText?.trim()
            || el.getAttribute('alt') || el.getAttribute('placeholder') || el.getAttribute('title');
    }
    const elements = [];
    const walker = document.createTreeWalker(document.body, NodeFilter.SHOW_ELEMENT);
    for (let n=0; n<10000 && elements.length<1000; n++) {
        const el = walker.nextNode();
        if (!el) break;
        if (!visible(el)) continue;
        const tag = el.localName;
        const disabled = el.matches(':disabled') || !!el.closest('[aria-disabled=true]');
        const clickable = !disabled && el.matches('a[href],button,input,select,[role=button],[role=link],[role=checkbox],[role=radio],[onclick]');
        const editable = !disabled && !el.readOnly && (el.isContentEditable ||
            el.matches('textarea,input:not([type]),input:is([type=text],[type=email],[type=password],[type=tel],[type=url],[type=search],[type=number])'));
        const label = labelOf(el);
        let text = null;
        if (tag!=='textarea' && !el.isContentEditable) {
            text = clickable ? el.innerText : Array.from(el.childNodes)
                .filter(n => n.nodeType===Node.TEXT_NODE).map(n => n.textContent).join(' ');
            text = text?.trim().slice(0,4096);
        }
        if (!text && !label && !clickable && !editable && !el.hasAttribute('role')) continue;
        if (captcha.test(text || label || '')) gate = 'waiting_for_sign_in';
        elements.push({
            resource_id:el.id || el.getAttribute('name'), class_name:tag, container_role:roleOf(el),
            content_desc:label?.slice(0,512) || null, text:text || null,
            clickable, editable, scrollable:el.scrollHeight>el.clientHeight
        });
    }
    return {package_name:location.origin==='null'?location.protocol+location.pathname:location.origin,
        title:document.title,activity_name:location.pathname,elements,metadata:{gate,...prompt}};
}"#;

const INTERACT: &str = r#"(action, key, value) => {
    const nodes = action==='click_text'
        ? Array.from(document.querySelectorAll('a,button,[role=button],[role=link],label,input[type=submit]'))
              .filter(el=>[el.innerText,el.getAttribute('aria-label'),el.value].some(t=>t?.trim()===key))
        : Array.from(document.querySelectorAll(key));
    const matches=nodes.filter(el=>el.checkVisibility({visibilityProperty:true}) && el.getClientRects().length);
    if (matches.length!==1) return false;
    const el=matches[0];
    if (el.matches(':disabled') || el.closest('[aria-disabled=true],[aria-hidden=true],[inert]')) return false;
    el.scrollIntoView({block:'center',behavior:'instant'});
    if (action.startsWith('click_')) {
        const box=el.getBoundingClientRect();
        const x=box.left+box.width/2, y=box.top+box.height/2;
        if(!el.contains(document.elementFromPoint(x,y))) return false;
        // Use native constraint state without triggering a submit or validation events.
        const button = el.closest('button,input[type=submit],input[type=image]');
        if (button?.form && ['submit','image'].includes(button.type)) {
            const controls = Array.from(button.form.elements);
            const field = controls.find(f => f.willValidate && f.validity.valueMissing);
            if (field) {
                const label = f => f.labels?.[0]?.innerText?.trim() || f.getAttribute('aria-label');
                const group = field.closest('fieldset,[role=radiogroup]');
                const legend = group?.querySelector('legend')?.innerText || group?.getAttribute('aria-label');
                const question = legend || label(field) || field.placeholder || field.name || 'Required field';
                let options = [];
                if (field.type==='radio') {
                    options = controls.filter(f => f.type==='radio' && f.name===field.name && !f.disabled)
                        .map(label).filter(Boolean);
                } else if (field instanceof HTMLSelectElement) {
                    options = Array.from(field.options).filter(o => !o.matches(':disabled') && o.value)
                        .map(o => o.label);
                }
                return {gate:'waiting_for_decision', question:question.slice(0,1024), options};
            }
        }
        el.click();
        return true;
    }
    if (action==='select_option') {
        if(!(el instanceof HTMLSelectElement) || !Array.from(el.options).some(o=>o.value===value && !o.matches(':disabled'))) return false;
    } else if (el.readOnly || !el.matches('textarea,input:not([type]),input:is([type=text],[type=email],[type=tel],[type=url],[type=search],[type=number])')) {
        return false;
    }
    el.focus();
    el.value=value;
    if (el.value!==value) return false;
    el.dispatchEvent(new Event('input',{bubbles:true,composed:true}));
    el.dispatchEvent(new Event('change',{bubbles:true}));
    return el.value===value;
}"#;

impl Session {
    // Use the world that provided the observation for the following action.
    // If a redirect replaces the frame, Chrome rejects the stale context.
    async fn observe_context(&mut self) -> Result<(), BrowserError> {
        let tree = self.command("Page.getFrameTree", json!({})).await?;
        let frame = &tree["frameTree"]["frame"];
        let url = field(frame, "url")?;
        if !(url.starts_with("http://") || url.starts_with("https://") || url == "about:blank") {
            return Err(BrowserError::Invalid("unsupported page origin"));
        }
        let world = self
            .command(
                "Page.createIsolatedWorld",
                json!({"frameId":frame["id"],"worldName":"autodroid"}),
            )
            .await?;
        self.context = Some(
            world["executionContextId"]
                .as_u64()
                .ok_or(BrowserError::NoPage)?,
        );
        Ok(())
    }

    async fn evaluate(
        &mut self,
        function: &'static str,
        args: Value,
        by_value: bool,
    ) -> Result<Value, BrowserError> {
        let result = self
            .command(
                "Runtime.evaluate",
                json!({
                    "contextId": self.context.ok_or(BrowserError::NoPage)?,
                    "expression":format!("({function})(...{args})"),
                    "returnByValue":by_value,
                    "userGesture": matches!(args[0].as_str(), Some("click_text" | "click_selector"))
                }),
            )
            .await?;
        if result.get("exceptionDetails").is_some() {
            return Err(BrowserError::Invalid("browser element operation failed"));
        }
        Ok(result["result"][if by_value { "value" } else { "objectId" }].clone())
    }

    pub(super) async fn observe(&mut self, id: &str) -> Result<ScreenSnapshot, BrowserError> {
        timeout(Duration::from_secs(10), async {
            loop {
                let observed = async {
                    self.select_page().await?;
                    self.observe_context().await?;
                    self.evaluate(OBSERVE, json!([]), true).await
                }
                .await;
                match observed {
                    Ok(page) if !page.is_null() => {
                        let mut screen: ScreenSnapshot = serde_json::from_value(page)
                            .map_err(|_| BrowserError::Protocol("DOM snapshot"))?;
                        screen.device_id = Some(id.to_owned());
                        return Ok(screen);
                    }
                    // A frame can change between world creation and evaluation.
                    Ok(_) | Err(BrowserError::Protocol(_) | BrowserError::NoPage) => {
                        sleep(Duration::from_millis(60)).await
                    }
                    Err(error) => return Err(error),
                }
            }
        })
        .await
        .map_err(|_| BrowserError::Timeout)?
    }

    pub(super) async fn exists(&mut self, css: &str) -> Result<bool, BrowserError> {
        Ok(self
            .evaluate("css=>!!document.querySelector(css)", json!([css]), true)
            .await?
            == true)
    }

    pub(super) async fn interact(
        &mut self,
        action: &str,
        key: &str,
        value: &str,
        mut screen: ScreenSnapshot,
    ) -> Result<(), BrowserError> {
        let result = self
            .evaluate(INTERACT, json!([action, key, value]), true)
            .await?;
        if result["gate"] == "waiting_for_decision" {
            screen.metadata = result;
            return Err(BrowserError::Gate(Box::new(screen)));
        }
        if result != true {
            return Err(BrowserError::Invalid(
                "element missing, ambiguous, blocked or unable to accept value",
            ));
        }
        Ok(())
    }

    pub(super) async fn upload(&mut self, css: &str, file: PathBuf) -> Result<(), BrowserError> {
        const FILE_INPUT: &str = "css => {
            const nodes = document.querySelectorAll(css);
            return nodes.length === 1 && nodes[0].matches('input[type=file]:enabled') ? nodes[0] : null;
        }";
        let object = self.evaluate(FILE_INPUT, json!([css]), false).await?;
        if !object.is_string() {
            return Err(BrowserError::Invalid("expected one file input"));
        }
        let result = self
            .command(
                "DOM.setFileInputFiles",
                json!({"objectId":object,"files":[file]}),
            )
            .await;
        let _ = self
            .command("Runtime.releaseObject", json!({"objectId":object}))
            .await;
        result.map(|_| ())
    }
}
