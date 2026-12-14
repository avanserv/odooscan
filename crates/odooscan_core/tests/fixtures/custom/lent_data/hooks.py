from odoo.tools import convert_file


def x_load_back(env):
    # The loader depends on this module, so it may be absent here.
    if env["ir.module.module"].search([("name", "=", "lent_data_loader")]):
        convert_file(env, "lent_data_loader", "extra/back.xml", {}, mode="init")
