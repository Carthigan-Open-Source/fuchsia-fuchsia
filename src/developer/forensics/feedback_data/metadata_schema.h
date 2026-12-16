// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVELOPER_FORENSICS_FEEDBACK_DATA_METADATA_SCHEMA_H_
#define SRC_DEVELOPER_FORENSICS_FEEDBACK_DATA_METADATA_SCHEMA_H_

namespace forensics {
namespace feedback_data {

constexpr const char* kMetadataSchema = R"({
   "type":"object",
   "snapshot_version": {
       "type": "string"
   },
   "metadata_version": {
       "type": "string"
   },
   "snapshot_uuid": {
      "type": "string"
   },
   "log_redaction_canary": {
      "type": "string"
   },
   "files": {
       "type": "object",
       "patternProperties":{
          "^.*$":{
             "type":"object",
             "properties":{
                "utc_boot_difference_nanos": {
                  "type": "integer"
                },
                "collection_duration_monotonic_nanos": {
                  "type": "integer"
                },
                "state":{
                   "type":"string",
                   "enum":[
                      "complete",
                      "partial",
                      "missing"
                   ]
                },
                "source":{
                   "type":"string",
                   "enum":[
                      "disk",
                      "stream"
                   ]
                },
                "boot_id":{
                   "type":"string"
                },
                "error":{
                   "type":"string"
                }
             },
             "required":[
                "state",
                "collection_duration_monotonic_nanos"
             ]
          }
       },
       "properties":{
          "annotations.json":{
             "type":"object",
             "properties":{
                "state":{
                   "type":"string",
                   "enum":[
                      "complete",
                      "partial",
                      "missing"
                   ]
                },
                "missing annotations":{
                   "type":"object",
                   "patternProperties":{
                      "^.*$":{
                         "type":"string"
                      }
                   }
                },
                "present annotations":{
                   "type":"array",
                   "items":{
                      "type":"string"
                   }
                }
             },
             "required":[
                "state",
                "missing annotations",
                "present annotations"
             ]
          }
       }
    },
    "required": [
      "snapshot_version",
      "metadata_version",
      "snapshot_uuid",
      "log_redaction_canary",
      "files"
    ]
})";

}  // namespace feedback_data
}  // namespace forensics

#endif  // SRC_DEVELOPER_FORENSICS_FEEDBACK_DATA_METADATA_SCHEMA_H_
