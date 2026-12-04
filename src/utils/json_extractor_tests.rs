/*
 * Parseable Server (C) 2022 - 2025 Parseable, Inc.
 *
 * This program is free software: you can redistribute it and/or modify
 * it under the terms of the GNU Affero General Public License as
 * published by the Free Software Foundation, either version 3 of the
 * License, or (at your option) any later version.
 *
 * This program is distributed in the hope that it will be useful,
 * but WITHOUT ANY WARRANTY; without even the implied warranty of
 * MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
 * GNU Affero General Public License for more details.
 *
 * You should have received a copy of the GNU Affero General Public License
 * along with this program.  If not, see <http://www.gnu.org/licenses/>.
 *
 */

//! `StrictValue` through actix-web's `Json` extractor decodes as the
//! pre-strict oracle does; the extractor-free half of this differential lives
//! in `parseable-json`.

use actix_web::{
    FromRequest,
    test::TestRequest,
    web::{Json, JsonConfig},
};

use crate::utils::json::strict::{
    StrictValue,
    test_support::{Oracle, corpus, fingerprint},
};

#[actix_web::test]
async fn strict_value_extractor_matches_oracle_on_differential_corpus() {
    for raw in corpus() {
        let (req, mut payload) = TestRequest::post()
            .insert_header(("content-type", "application/json"))
            .app_data(JsonConfig::default().limit(16 * 1024 * 1024))
            .set_payload(raw.clone())
            .to_http_parts();
        let old = Json::<Oracle>::from_request(&req, &mut payload)
            .await
            .map(|v| fingerprint(v.0.0))
            .map_err(|e| e.to_string());
        let (req, mut payload) = TestRequest::post()
            .insert_header(("content-type", "application/json"))
            .app_data(JsonConfig::default().limit(16 * 1024 * 1024))
            .set_payload(raw)
            .to_http_parts();
        let new = Json::<StrictValue>::from_request(&req, &mut payload)
            .await
            .map(|v| fingerprint(v.into_inner().into_inner()))
            .map_err(|e| e.to_string());
        assert_eq!(new, old, "extractor");
    }
}
